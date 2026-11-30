//! Command-line interface.
//!
//! ```text
//! kvguard [OPTIONS] -- <COMMAND> [ARGS...]   wrap a command (sidecar proxy, summary on exit)
//! kvguard [OPTIONS]                          standalone proxy + live TUI
//! kvguard check <FILES>...                   offline CI gate (alias: ci)
//! kvguard diff <BEFORE> <AFTER>              offline two-request prefix diff
//! kvguard heal <INPUT>                       apply safe heal rules to a request payload offline
//! kvguard attach                             live TUI for a running wrapper
//! ```

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::ci::{CheckOptions, CheckSort, ReportFormat};
use crate::config::{BackendHint, Config, DEFAULT_PREFILL_TOK_PER_SEC, HealOptions, Upstreams};
use crate::provider::ApiKind;

#[derive(Debug, Parser)]
#[command(
    name = "kvguard",
    version,
    about = "Local proxy & TUI that catches prompt/KV cache prefix misses and heals requests.",
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    #[command(flatten)]
    pub proxy: ProxyArgs,

    /// Command to run behind the proxy (everything after `--`).
    #[arg(last = true, value_name = "COMMAND")]
    pub wrapped: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Replay request fixtures / recorded traces and fail on prefix busts.
    #[command(alias = "ci")]
    Check(CheckArgs),
    /// Open the live TUI for a kvguard proxy started in wrapper mode.
    Attach(AttachArgs),
    /// Print a running proxy's totals (`--line` for shell prompts and editor status lines).
    Status(StatusArgs),
    /// Inspect built-in provider cache pricing tables or estimate turn costs.
    Prices(PricesArgs),
    /// Compare two request payloads offline and pinpoint any KV cache prefix bust.
    Diff(DiffArgs),
    /// Canonicalize and heal a request payload offline (`tools[]`, schema keys, headers).
    Heal(HealCmdArgs),
}

#[derive(Debug, Clone, Args)]
pub struct HealCmdArgs {
    /// Input request file: `.json` or `.jsonl` (supports `file.jsonl:LINE`).
    #[arg(value_name = "INPUT")]
    pub input: String,
    /// Write output JSON to this file instead of stdout.
    #[arg(long, short = 'o')]
    pub output: Option<PathBuf>,
    /// Force the API format instead of inferring it from the request.
    #[arg(long, value_enum)]
    pub api: Option<ApiKind>,
    /// Emit a structured report (`source`, `api`, `changed`, `heal_actions`, `request`) instead of raw request JSON.
    #[arg(long)]
    pub json: bool,
    /// Exit 1 if any safe heal rule would rewrite the input payload.
    #[arg(long)]
    pub check: bool,
    /// Rewrite INPUT in place when any heal rule changes the payload.
    #[arg(long, short = 'i', conflicts_with_all = ["output", "json", "check"])]
    pub in_place: bool,
    #[command(flatten)]
    pub heal_rules: HealArgs,
}

impl HealCmdArgs {
    pub fn to_options(&self) -> crate::ci::HealCmdOptions {
        crate::ci::HealCmdOptions {
            input: self.input.clone(),
            heal_options: self.heal_rules.options(),
            api: self.api,
        }
    }
}

/// Output format for `kvguard diff`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum DiffFormat {
    #[default]
    Human,
    Json,
    Markdown,
    Sarif,
    Junit,
}

#[derive(Debug, Clone, Args)]
pub struct DiffArgs {
    /// Baseline (earlier) request file: `.json` or `.jsonl` (supports `file.jsonl:LINE`).
    #[arg(value_name = "BEFORE")]
    pub parent: String,
    /// Follow-up (newer) request file: `.json` or `.jsonl` (supports `file.jsonl:LINE`).
    #[arg(value_name = "AFTER")]
    pub current: String,
    /// Apply safe heal rules before diffing (simulates `kvguard --heal`).
    #[arg(long)]
    pub heal: bool,
    /// Force the API format instead of inferring it from each request.
    #[arg(long, value_enum)]
    pub api: Option<ApiKind>,
    /// Chat template to verify rendered prompts for local models.
    #[arg(long)]
    pub chat_template: Option<PathBuf>,
    /// JSON file overriding list prices (same format as the proxy's `--prices`).
    #[arg(long)]
    pub prices: Option<PathBuf>,
    /// Exit 1 when the prefix breaks between BEFORE and AFTER.
    #[arg(long)]
    pub fail_on_bust: bool,
    /// Exit 1 when `--heal` rewrote any part of BEFORE or AFTER.
    #[arg(long)]
    pub fail_on_heal: bool,
    /// Exit 1 when estimated 5m bust waste exceeds this USD threshold.
    #[arg(long)]
    pub max_waste_usd: Option<f64>,
    /// Exit 1 when prefix reuse rate drops below this value (0.0–1.0).
    #[arg(long)]
    pub min_hit_rate: Option<f64>,
    /// Output format (`human`, `json`, `markdown`, `sarif`, or `junit`).
    #[arg(long, value_enum, default_value_t = DiffFormat::Human)]
    pub format: DiffFormat,
    /// Output machine-readable JSON (shorthand for `--format json`).
    #[arg(long)]
    pub json: bool,
    /// Write the diff report to this file instead of stdout.
    #[arg(long, short = 'o')]
    pub output: Option<PathBuf>,
    #[command(flatten)]
    pub heal_rules: HealArgs,
}

impl DiffArgs {
    pub fn effective_format(&self) -> DiffFormat {
        if self.json {
            DiffFormat::Json
        } else {
            self.format
        }
    }

    pub fn to_options(&self) -> crate::ci::DiffOptions {
        crate::ci::DiffOptions {
            parent: self.parent.clone(),
            current: self.current.clone(),
            heal: self.heal,
            heal_options: self.heal_rules.options(),
            api: self.api,
            chat_template: self.chat_template.clone(),
            min_hit_rate: self.min_hit_rate,
        }
    }
}

/// Sort order for `kvguard prices` table / JSON rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum PricesSort {
    #[default]
    Table,
    Pattern,
    Input,
    Write,
    Read,
    Savings,
    /// Sort descending by cached-read percentage discount `(input - cache_read) / input * 100`.
    #[value(name = "savings-pct")]
    SavingsPct,
    /// Sort ascending by cached-read break-even threshold `(cache_write - input) / (input - cache_read)`.
    #[value(name = "breakeven")]
    Breakeven,
}

/// Output format for `kvguard prices`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum PricesFormat {
    #[default]
    Markdown,
    Json,
    Csv,
}

#[derive(Debug, Clone, Args)]
pub struct PricesArgs {
    /// Inspect pricing and cache waste estimates for a single model ID.
    #[arg(long)]
    pub model: Option<String>,
    /// Token count used when estimating USD savings/waste (default: 1,000,000).
    #[arg(long, default_value_t = 1_000_000)]
    pub tokens: u64,
    /// JSON file overriding list prices (same format as the proxy's `--prices`).
    #[arg(long)]
    pub prices: Option<PathBuf>,
    /// Validate a `--prices` JSON override file without applying it to any trace run.
    #[arg(long, value_name = "FILE")]
    pub validate: Option<PathBuf>,
    /// Filter price table rows by case-insensitive pattern substring.
    #[arg(long, value_name = "PATTERN")]
    pub filter: Option<String>,
    /// Exclude price table rows matching this case-insensitive pattern substring.
    #[arg(long, value_name = "PATTERN")]
    pub exclude: Option<String>,
    /// Sort price table rows (`table`, `pattern`, `input`, `read`, or `savings`).
    #[arg(long, value_enum, default_value_t = PricesSort::Table)]
    pub sort: PricesSort,
    /// Keep only models saving at least this many USD/1M tokens (`input - cache_read`).
    #[arg(long, value_name = "USD")]
    pub min_savings: Option<f64>,
    /// Keep only models whose cached-read percentage savings (`(input - cache_read) / input * 100`) is at least PCT.
    #[arg(long, value_name = "PCT")]
    pub min_savings_pct: Option<f64>,
    /// Keep only models whose cached-read percentage savings (`(input - cache_read) / input * 100`) is at most PCT.
    #[arg(long, value_name = "PCT")]
    pub max_savings_pct: Option<f64>,
    /// Keep only models whose cached-read break-even threshold is at least READS cached reads.
    #[arg(long, value_name = "READS")]
    pub min_breakeven_reads: Option<f64>,
    /// Keep only models whose cached-read break-even threshold is at most READS cached reads.
    #[arg(long, value_name = "READS")]
    pub max_breakeven_reads: Option<f64>,
    /// Keep only models saving at most this many USD/1M tokens (`input - cache_read`).
    #[arg(long, value_name = "USD")]
    pub max_savings: Option<f64>,
    /// Keep only models whose input price is at least USD/1M tokens.
    #[arg(long, value_name = "USD")]
    pub min_input: Option<f64>,
    /// Keep only models whose input price is at most USD/1M tokens.
    #[arg(long, value_name = "USD")]
    pub max_input: Option<f64>,
    /// Keep only models whose cached read price is at least USD/1M tokens.
    #[arg(long, value_name = "USD")]
    pub min_read: Option<f64>,
    /// Keep only models whose cached read price is at most USD/1M tokens.
    #[arg(long, value_name = "USD")]
    pub max_read: Option<f64>,
    /// Keep only models whose cache write price is at least USD/1M tokens.
    #[arg(long, value_name = "USD")]
    pub min_write: Option<f64>,
    /// Keep only models whose cache write price is at most USD/1M tokens.
    #[arg(long, value_name = "USD")]
    pub max_write: Option<f64>,
    /// Show at most N models after filtering and sorting.
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
    /// Reverse the sort order of matching models.
    #[arg(long, short = 'r')]
    pub reverse: bool,
    /// Keep only models with zero cache-write surcharge (`cache_write <= input`).
    #[arg(long)]
    pub no_write_surcharge: bool,
    /// Keep only models that charge a cache-write surcharge (`cache_write > input`).
    #[arg(long, conflicts_with = "no_write_surcharge")]
    pub only_write_surcharge: bool,
    /// Show only entries loaded from `--prices` overrides (skip built-in table rows).
    #[arg(long)]
    pub overrides_only: bool,
    /// Show only built-in table rows (ignore active `--prices` overrides when listing).
    #[arg(long, conflicts_with = "overrides_only")]
    pub builtin_only: bool,
    /// Keep only models whose minimum cacheable prompt threshold is at least TOKENS.
    #[arg(long, value_name = "TOKENS")]
    pub min_cacheable: Option<u64>,
    /// Keep only models whose minimum cacheable prompt threshold is at most TOKENS.
    #[arg(long, value_name = "TOKENS")]
    pub max_cacheable: Option<u64>,
    /// Exit with non-zero status when zero models match the active filters.
    #[arg(long)]
    pub require_match: bool,
    /// Output format (`markdown`, `json`, or `csv`).
    #[arg(long, value_enum, default_value_t = PricesFormat::Markdown)]
    pub format: PricesFormat,
    /// Output machine-readable JSON (shorthand for `--format json`).
    #[arg(long)]
    pub json: bool,
    /// Write pricing output to this file instead of stdout.
    #[arg(long, short = 'o')]
    pub output: Option<PathBuf>,
}

impl PricesArgs {
    pub fn effective_format(&self) -> PricesFormat {
        if self.json {
            PricesFormat::Json
        } else {
            self.format
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct StatusArgs {
    /// Proxy URL (default: the most recent wrapper, else http://127.0.0.1:4141).
    #[arg(long)]
    pub url: Option<String>,
    /// Control token (default: read from the wrapper's attach file).
    #[arg(long, env = "KVGUARD_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
    /// One compact line; prints `kvguard off` (exit 0) when no proxy is running.
    #[arg(long)]
    pub line: bool,
    /// Output machine-readable JSON snapshot from the running proxy.
    #[arg(long, conflicts_with = "line")]
    pub json: bool,
}

/// Heal-rule flags shared by the proxy and `check`.
#[derive(Debug, Clone, Args)]
pub struct HealArgs {
    /// Pin ISO-8601 times in the system prompt to the session start (the model then sees
    /// the start time, not the current time).
    #[arg(long)]
    pub pin_timestamps: bool,
    /// Move a volatile `gitStatus:` section from the system prompt to the newest turn.
    #[arg(long)]
    pub relocate_git_status: bool,
    /// Strip `<think>` blocks from assistant turns before the latest user message
    /// (local Qwen/DeepSeek models).
    #[arg(long)]
    pub normalize_think_tags: bool,
}

impl HealArgs {
    fn options(&self) -> HealOptions {
        HealOptions {
            pin_timestamps: self.pin_timestamps,
            relocate_git_status: self.relocate_git_status,
            normalize_think_tags: self.normalize_think_tags,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct ProxyArgs {
    /// Apply the safe heal rules (tool ordering, schema key order, cache hints, slot routing;
    /// billing header removed on non-Anthropic backends). Toggle live with `h` in the TUI.
    #[arg(long)]
    pub heal: bool,
    /// Token required by the control endpoints (`/__kvguard/*`); random when unset.
    #[arg(long, env = "KVGUARD_TOKEN", hide_env_values = true)]
    pub control_token: Option<String>,
    /// JSON file overriding list prices: {"model-substring": {"input": 3.0,
    /// "cache_write": 3.75, "cache_read": 0.3}} in USD per million tokens.
    #[arg(long)]
    pub prices: Option<PathBuf>,
    /// Listen port on 127.0.0.1 (default: 4141, or a free port when 4141 is busy).
    #[arg(long, env = "KVGUARD_PORT")]
    pub port: Option<u16>,
    /// Forward every API family to this upstream (e.g. http://127.0.0.1:8080 for llama-server).
    #[arg(long, env = "KVGUARD_TARGET")]
    pub target: Option<String>,
    /// Upstream server type (auto probes llama-server's /props and /slots).
    #[arg(long, value_enum, default_value_t = BackendHint::Auto)]
    pub backend: BackendHint,
    /// llama-server parallel slot count, overriding the probe.
    #[arg(long)]
    pub slots: Option<u32>,
    /// Chat template (.jinja or tokenizer_config.json) to detect template drift on local models.
    #[arg(long)]
    pub chat_template: Option<PathBuf>,
    /// Reference prefill speed (tokens/s) until llama-server timings calibrate it.
    #[arg(long, default_value_t = DEFAULT_PREFILL_TOK_PER_SEC)]
    pub prefill_tps: f64,
    /// Append every forwarded request body to this JSONL file (input for `kvguard check`).
    #[arg(long)]
    pub record: Option<PathBuf>,
    /// Report PARTIAL when the provider serves less than this share of what the previous
    /// turn cached (0.0–1.0).
    #[arg(long, default_value_t = crate::monitor::DEFAULT_PARTIAL_THRESHOLD)]
    pub partial_threshold: f64,
    /// Standalone mode: print one line per turn instead of the full-screen TUI.
    #[arg(long)]
    pub no_tui: bool,
    #[command(flatten)]
    pub heal_rules: HealArgs,
}

impl ProxyArgs {
    /// Build the runtime configuration; `env` reads the caller's original environment.
    pub fn to_config(&self, env: impl Fn(&str) -> Option<String>) -> Config {
        let mut config = Config::new(Upstreams::resolve(self.target.as_deref(), env));
        config.heal_on_start = self.heal;
        config.heal_options = self.heal_rules.options();
        config.backend_hint = self.backend;
        config.slots_override = self.slots;
        config.chat_template = self.chat_template.clone();
        config.prefill_tok_per_sec = self.prefill_tps;
        config.record = self.record.clone();
        config.partial_threshold = self.partial_threshold;
        config.control_token = self.control_token.clone();
        config
    }
}

#[derive(Debug, Clone, Args)]
pub struct CheckArgs {
    /// Request files: `.json` (one request) or `.jsonl` (one per line); globs are expanded.
    #[arg(required = true, value_name = "FILES")]
    pub files: Vec<String>,
    /// Fail when the estimated prefix reuse rate drops below this value (0.0–1.0).
    #[arg(long)]
    pub min_hit_rate: Option<f64>,
    /// Fail when fewer than N requests are analyzed (prevents empty/single-turn CI passes).
    #[arg(long, value_name = "N")]
    pub min_requests: Option<usize>,
    /// Fail when any request breaks its parent's prefix.
    #[arg(long)]
    pub fail_on_bust: bool,
    /// Fail when total prefix busts exceed this count.
    #[arg(long, value_name = "N")]
    pub max_busts: Option<usize>,
    /// Fail when total estimated bust waste exceeds this USD threshold.
    #[arg(long)]
    pub max_waste_usd: Option<f64>,
    /// Only analyze requests whose model ID matches this case-insensitive substring.
    #[arg(long, value_name = "PATTERN")]
    pub model: Option<String>,
    /// Exclude requests whose model ID matches this case-insensitive substring.
    #[arg(long, value_name = "PATTERN")]
    pub exclude_model: Option<String>,
    /// Keep only turns belonging to this branch label after session tree lineage is built.
    #[arg(long, value_name = "LABEL")]
    pub branch: Option<String>,
    /// Exclude turns belonging to this branch label after session tree lineage is built.
    #[arg(long, value_name = "LABEL")]
    pub exclude_branch: Option<String>,
    /// Sort report rows (`turn`, `waste`, or `reuse`).
    #[arg(long, value_enum, default_value_t = CheckSort::Turn)]
    pub sort: CheckSort,
    /// Cap per-row Markdown/JSON tables to the first N ordered rows while preserving overall totals.
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
    /// Only list busted turns in Markdown/JSON rows while preserving overall summary totals.
    #[arg(long)]
    pub only_busts: bool,
    /// Emit overall check metrics and verdict without per-row Markdown/JSON tables.
    #[arg(long)]
    pub summary_only: bool,
    /// Apply heal rules before analysis.
    #[arg(long)]
    pub heal: bool,
    /// Fail when any analyzed request required healing (`--heal`).
    #[arg(long)]
    pub fail_on_heal: bool,
    /// Force the API format instead of inferring it from each request.
    #[arg(long, value_enum)]
    pub api: Option<ApiKind>,
    /// Chat template to verify rendered prompts for local models.
    #[arg(long)]
    pub chat_template: Option<PathBuf>,
    /// JSON file overriding list prices (same format as the proxy's `--prices`).
    #[arg(long)]
    pub prices: Option<PathBuf>,
    /// Output report format (`markdown`, `json`, `sarif`, or `junit`).
    #[arg(long, value_enum, default_value_t = ReportFormat::Markdown)]
    pub format: ReportFormat,
    /// Output machine-readable JSON (shorthand for `--format json`).
    #[arg(long, conflicts_with = "format")]
    pub json: bool,
    /// Write the report to this file instead of stdout.
    #[arg(long, short = 'o')]
    pub output: Option<PathBuf>,
    #[command(flatten)]
    pub heal_rules: HealArgs,
}

impl CheckArgs {
    pub fn effective_format(&self) -> ReportFormat {
        if self.json {
            ReportFormat::Json
        } else {
            self.format
        }
    }

    pub fn to_options(&self) -> CheckOptions {
        CheckOptions {
            inputs: self.files.clone(),
            min_hit_rate: self.min_hit_rate,
            min_requests: self.min_requests,
            fail_on_bust: self.fail_on_bust,
            max_busts: self.max_busts,
            max_waste_usd: self.max_waste_usd,
            model: self.model.clone(),
            exclude_model: self.exclude_model.clone(),
            branch: self.branch.clone(),
            exclude_branch: self.exclude_branch.clone(),
            sort: self.sort,
            limit: self.limit,
            only_busts: self.only_busts,
            summary_only: self.summary_only,
            heal: self.heal,
            fail_on_heal: self.fail_on_heal,
            heal_options: self.heal_rules.options(),
            api: self.api,
            chat_template: self.chat_template.clone(),
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct AttachArgs {
    /// Proxy URL (default: the most recent wrapper, else http://127.0.0.1:4141).
    #[arg(long)]
    pub url: Option<String>,
    /// Control token (default: read from the wrapper's attach file).
    #[arg(long, env = "KVGUARD_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wrapper_invocation() {
        let cli = Cli::try_parse_from([
            "kvguard",
            "--heal",
            "--target",
            "http://127.0.0.1:8080",
            "--",
            "opencode",
            "--model",
            "x",
        ])
        .expect("parse");
        assert!(cli.proxy.heal);
        assert_eq!(cli.wrapped, ["opencode", "--model", "x"]);
        assert!(cli.command.is_none());
    }

    #[test]
    fn parses_ci_alias() {
        let cli = Cli::try_parse_from([
            "kvguard",
            "ci",
            "a.json",
            "--min-hit-rate",
            "0.95",
            "--fail-on-bust",
            "--format",
            "sarif",
            "-o",
            "kvguard.sarif",
        ])
        .expect("parse");
        let Some(Command::Check(args)) = cli.command else {
            panic!("expected check");
        };
        assert_eq!(args.min_hit_rate, Some(0.95));
        assert!(args.fail_on_bust);
        assert_eq!(args.format, ReportFormat::Sarif);
        assert_eq!(args.output, Some(PathBuf::from("kvguard.sarif")));
    }

    #[test]
    fn parses_diff_subcommand() {
        let cli = Cli::try_parse_from([
            "kvguard",
            "diff",
            "trace.jsonl:1",
            "trace.jsonl:2",
            "--heal",
            "--fail-on-bust",
            "--json",
        ])
        .expect("parse");
        let Some(Command::Diff(args)) = cli.command else {
            panic!("expected diff");
        };
        assert_eq!(args.parent, "trace.jsonl:1");
        assert_eq!(args.current, "trace.jsonl:2");
        assert!(args.heal);
        assert!(args.fail_on_bust);
        assert!(args.json);
    }

    #[test]
    fn parses_heal_subcommand() {
        let cli = Cli::try_parse_from([
            "kvguard",
            "heal",
            "trace.jsonl:2",
            "--pin-timestamps",
            "--json",
            "-o",
            "healed.json",
        ])
        .expect("parse");
        let Some(Command::Heal(args)) = cli.command else {
            panic!("expected heal");
        };
        assert_eq!(args.input, "trace.jsonl:2");
        assert!(args.heal_rules.pin_timestamps);
        assert!(args.json);
        assert_eq!(args.output, Some(PathBuf::from("healed.json")));
    }

    #[test]
    fn parses_status_json_and_check_max_waste_usd() {
        let status_cli = Cli::try_parse_from(["kvguard", "status", "--json"]).expect("status json");
        let Some(Command::Status(status_args)) = status_cli.command else {
            panic!("expected status");
        };
        assert!(status_args.json);
        assert!(!status_args.line);

        let check_cli =
            Cli::try_parse_from(["kvguard", "check", "trace.jsonl", "--max-waste-usd", "0.25"])
                .expect("check max waste");
        let Some(Command::Check(check_args)) = check_cli.command else {
            panic!("expected check");
        };
        assert_eq!(check_args.max_waste_usd, Some(0.25));
        assert_eq!(check_args.to_options().max_waste_usd, Some(0.25));

        let filtered_cli = Cli::try_parse_from([
            "kvguard",
            "check",
            "trace.jsonl",
            "--only-busts",
            "--summary-only",
        ])
        .expect("check only busts and summary only");
        let Some(Command::Check(filtered_args)) = filtered_cli.command else {
            panic!("expected check");
        };
        assert!(filtered_args.only_busts);
        assert!(filtered_args.to_options().only_busts);
        assert!(filtered_args.summary_only);
        assert!(filtered_args.to_options().summary_only);

        let diff_cli = Cli::try_parse_from([
            "kvguard",
            "diff",
            "a.json",
            "b.json",
            "--max-waste-usd",
            "0.05",
        ])
        .expect("diff max waste");
        let Some(Command::Diff(diff_args)) = diff_cli.command else {
            panic!("expected diff");
        };
        assert_eq!(diff_args.max_waste_usd, Some(0.05));
        assert_eq!(diff_args.effective_format(), DiffFormat::Human);

        let diff_md = Cli::try_parse_from([
            "kvguard", "diff", "a.json", "b.json", "--format", "markdown",
        ])
        .expect("diff markdown");
        let Some(Command::Diff(md_args)) = diff_md.command else {
            panic!("expected diff");
        };
        assert_eq!(md_args.effective_format(), DiffFormat::Markdown);

        let diff_sarif = Cli::try_parse_from([
            "kvguard",
            "diff",
            "a.json",
            "b.json",
            "--format",
            "sarif",
            "-o",
            "diff.sarif",
        ])
        .expect("diff sarif");
        let Some(Command::Diff(sarif_args)) = diff_sarif.command else {
            panic!("expected diff");
        };
        assert_eq!(sarif_args.effective_format(), DiffFormat::Sarif);
        assert_eq!(sarif_args.output, Some(PathBuf::from("diff.sarif")));

        let prices_val = Cli::try_parse_from([
            "kvguard",
            "prices",
            "--validate",
            "custom-prices.json",
            "--json",
        ])
        .expect("prices validate");
        let Some(Command::Prices(p_args)) = prices_val.command else {
            panic!("expected prices");
        };
        assert_eq!(p_args.validate, Some(PathBuf::from("custom-prices.json")));
        assert!(p_args.json);

        let check_json = Cli::try_parse_from(["kvguard", "check", "trace.jsonl", "--json"])
            .expect("check --json");
        let Some(Command::Check(cj_args)) = check_json.command else {
            panic!("expected check");
        };
        assert_eq!(cj_args.effective_format(), ReportFormat::Json);
        assert!(
            Cli::try_parse_from([
                "kvguard",
                "check",
                "trace.jsonl",
                "--json",
                "--format",
                "sarif"
            ])
            .is_err()
        );

        let diff_min_hit = Cli::try_parse_from([
            "kvguard",
            "diff",
            "a.json",
            "b.json",
            "--min-hit-rate",
            "0.9",
        ])
        .expect("diff min hit rate");
        let Some(Command::Diff(dmh_args)) = diff_min_hit.command else {
            panic!("expected diff");
        };
        assert_eq!(dmh_args.min_hit_rate, Some(0.9));
        assert_eq!(dmh_args.to_options().min_hit_rate, Some(0.9));

        let ex_cli = Cli::try_parse_from([
            "kvguard",
            "check",
            "trace.jsonl",
            "--exclude-model",
            "haiku",
        ])
        .expect("check exclude model");
        let Some(Command::Check(ex_args)) = ex_cli.command else {
            panic!("expected check");
        };
        assert_eq!(ex_args.exclude_model.as_deref(), Some("haiku"));
        assert_eq!(ex_args.to_options().exclude_model.as_deref(), Some("haiku"));

        let sort_cli = Cli::try_parse_from(["kvguard", "prices", "--sort", "savings", "--json"])
            .expect("prices sort savings");
        let Some(Command::Prices(s_args)) = sort_cli.command else {
            panic!("expected prices");
        };
        assert_eq!(s_args.sort, PricesSort::Savings);

        let branch_cli =
            Cli::try_parse_from(["kvguard", "check", "trace.jsonl", "--branch", "main"])
                .expect("check branch");
        let Some(Command::Check(b_args)) = branch_cli.command else {
            panic!("expected check");
        };
        assert_eq!(b_args.branch.as_deref(), Some("main"));
        assert_eq!(b_args.to_options().branch.as_deref(), Some("main"));

        let ex_branch_cli = Cli::try_parse_from([
            "kvguard",
            "check",
            "trace.jsonl",
            "--exclude-branch",
            "sub-1",
        ])
        .expect("check exclude-branch");
        let Some(Command::Check(eb_args)) = ex_branch_cli.command else {
            panic!("expected check");
        };
        assert_eq!(eb_args.exclude_branch.as_deref(), Some("sub-1"));
        assert_eq!(
            eb_args.to_options().exclude_branch.as_deref(),
            Some("sub-1")
        );

        let lim_cli = Cli::try_parse_from(["kvguard", "check", "trace.jsonl", "--limit", "5"])
            .expect("check limit");
        let Some(Command::Check(l_args)) = lim_cli.command else {
            panic!("expected check");
        };
        assert_eq!(l_args.limit, Some(5));
        assert_eq!(l_args.to_options().limit, Some(5));

        let min_sav_cli = Cli::try_parse_from(["kvguard", "prices", "--min-savings", "0.15"])
            .expect("prices min-savings");
        let Some(Command::Prices(ms_args)) = min_sav_cli.command else {
            panic!("expected prices");
        };
        assert_eq!(ms_args.min_savings, Some(0.15));

        let max_in_cli = Cli::try_parse_from(["kvguard", "prices", "--max-input", "0.5"])
            .expect("prices max-input");
        let Some(Command::Prices(mi_args)) = max_in_cli.command else {
            panic!("expected prices");
        };
        assert_eq!(mi_args.max_input, Some(0.5));
        assert_eq!(mi_args.effective_format(), PricesFormat::Markdown);

        let csv_cli = Cli::try_parse_from(["kvguard", "prices", "--format", "csv"])
            .expect("prices format csv");
        let Some(Command::Prices(csv_args)) = csv_cli.command else {
            panic!("expected prices");
        };
        assert_eq!(csv_args.effective_format(), PricesFormat::Csv);

        let check_sort_cli =
            Cli::try_parse_from(["kvguard", "check", "trace.jsonl", "--sort", "waste"])
                .expect("check sort waste");
        let Some(Command::Check(cs_args)) = check_sort_cli.command else {
            panic!("expected check");
        };
        assert_eq!(cs_args.sort, CheckSort::Waste);
        assert_eq!(cs_args.to_options().sort, CheckSort::Waste);

        let ex_prices_cli = Cli::try_parse_from([
            "kvguard",
            "prices",
            "--filter",
            "yi",
            "--exclude",
            "lightning",
            "--format",
            "json",
        ])
        .expect("prices --filter --exclude");
        let Some(Command::Prices(ep_args)) = ex_prices_cli.command else {
            panic!("expected prices");
        };
        assert_eq!(ep_args.filter.as_deref(), Some("yi"));
        assert_eq!(ep_args.exclude.as_deref(), Some("lightning"));
        assert_eq!(ep_args.effective_format(), PricesFormat::Json);

        let diff_junit_cli =
            Cli::try_parse_from(["kvguard", "diff", "a.json", "b.json", "--format", "junit"])
                .expect("diff format junit");
        let Some(Command::Diff(dj_args)) = diff_junit_cli.command else {
            panic!("expected diff");
        };
        assert_eq!(dj_args.effective_format(), DiffFormat::Junit);

        let min_in_cli = Cli::try_parse_from([
            "kvguard",
            "prices",
            "--min-input",
            "0.25",
            "--max-input",
            "1.0",
        ])
        .expect("prices --min-input --max-input");
        let Some(Command::Prices(mi_range)) = min_in_cli.command else {
            panic!("expected prices");
        };
        assert_eq!(mi_range.min_input, Some(0.25));
        assert_eq!(mi_range.max_input, Some(1.0));

        let sav_cli = Cli::try_parse_from([
            "kvguard",
            "prices",
            "--min-savings",
            "0.10",
            "--max-savings",
            "1.00",
        ])
        .expect("prices --min-savings --max-savings");
        let Some(Command::Prices(sv_range)) = sav_cli.command else {
            panic!("expected prices");
        };
        assert_eq!(sv_range.min_savings, Some(0.10));
        assert_eq!(sv_range.max_savings, Some(1.00));

        let wr_cli = Cli::try_parse_from([
            "kvguard",
            "prices",
            "--min-write",
            "0.20",
            "--max-write",
            "1.50",
            "--sort",
            "write",
        ])
        .expect("prices --min-write --max-write --sort write");
        let Some(Command::Prices(wr_args)) = wr_cli.command else {
            panic!("expected prices");
        };
        assert_eq!(wr_args.min_write, Some(0.20));
        assert_eq!(wr_args.max_write, Some(1.50));
        assert_eq!(wr_args.sort, PricesSort::Write);
        assert!(!wr_args.reverse);

        let rev_cli = Cli::try_parse_from(["kvguard", "prices", "--sort", "input", "--reverse"])
            .expect("prices --reverse");
        let Some(Command::Prices(rev_args)) = rev_cli.command else {
            panic!("expected prices");
        };
        assert_eq!(rev_args.sort, PricesSort::Input);
        assert!(rev_args.reverse);

        let pct_cli = Cli::try_parse_from(["kvguard", "prices", "--min-savings-pct", "85"])
            .expect("prices --min-savings-pct");
        let Some(Command::Prices(pct_args)) = pct_cli.command else {
            panic!("expected prices");
        };
        assert_eq!(pct_args.min_savings_pct, Some(85.0));

        let pct_band_cli = Cli::try_parse_from([
            "kvguard",
            "prices",
            "--max-savings-pct",
            "80",
            "--sort",
            "savings-pct",
        ])
        .expect("prices --max-savings-pct --sort savings-pct");
        let Some(Command::Prices(pct_band_args)) = pct_band_cli.command else {
            panic!("expected prices");
        };
        assert_eq!(pct_band_args.max_savings_pct, Some(80.0));
        assert_eq!(pct_band_args.sort, PricesSort::SavingsPct);

        let be_cli = Cli::try_parse_from([
            "kvguard",
            "prices",
            "--min-breakeven-reads",
            "0.1",
            "--max-breakeven-reads",
            "0.5",
            "--sort",
            "breakeven",
        ])
        .expect("prices --min-breakeven-reads --max-breakeven-reads --sort breakeven");
        let Some(Command::Prices(be_args)) = be_cli.command else {
            panic!("expected prices");
        };
        assert_eq!(be_args.min_breakeven_reads, Some(0.1));
        assert_eq!(be_args.max_breakeven_reads, Some(0.5));
        assert_eq!(be_args.sort, PricesSort::Breakeven);
        assert!(!be_args.no_write_surcharge);

        let no_wr_cli = Cli::try_parse_from(["kvguard", "prices", "--no-write-surcharge"])
            .expect("prices --no-write-surcharge");
        let Some(Command::Prices(no_wr_args)) = no_wr_cli.command else {
            panic!("expected prices");
        };
        assert!(no_wr_args.no_write_surcharge);
        assert!(!no_wr_args.only_write_surcharge);

        let only_wr_cli = Cli::try_parse_from(["kvguard", "prices", "--only-write-surcharge"])
            .expect("prices --only-write-surcharge");
        let Some(Command::Prices(only_wr_args)) = only_wr_cli.command else {
            panic!("expected prices");
        };
        assert!(only_wr_args.only_write_surcharge);
        assert!(!only_wr_args.no_write_surcharge);

        assert!(
            Cli::try_parse_from([
                "kvguard",
                "prices",
                "--no-write-surcharge",
                "--only-write-surcharge",
            ])
            .is_err()
        );

        let builtin_cli = Cli::try_parse_from(["kvguard", "prices", "--builtin-only"])
            .expect("prices --builtin-only");
        let Some(Command::Prices(builtin_args)) = builtin_cli.command else {
            panic!("expected prices");
        };
        assert!(builtin_args.builtin_only);
        assert!(!builtin_args.overrides_only);

        assert!(
            Cli::try_parse_from(["kvguard", "prices", "--overrides-only", "--builtin-only"])
                .is_err()
        );

        let cacheable_cli = Cli::try_parse_from([
            "kvguard",
            "prices",
            "--min-cacheable",
            "2048",
            "--max-cacheable",
            "4096",
        ])
        .expect("prices --min-cacheable/--max-cacheable");
        let Some(Command::Prices(cacheable_args)) = cacheable_cli.command else {
            panic!("expected prices");
        };
        assert_eq!(cacheable_args.min_cacheable, Some(2048));
        assert_eq!(cacheable_args.max_cacheable, Some(4096));
    }
}
