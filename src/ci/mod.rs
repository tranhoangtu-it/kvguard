//! `kvguard check` / `kvguard ci`: replay recorded requests offline and fail the build when the
//! prompt prefix breaks anywhere other than the newly appended tail.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::canonicalizer::Healer;
use crate::config::HealOptions;
use crate::diff::{Diagnosis, analyze, jinja_verifier::JinjaVerifier};
use crate::lineage::{MatchKind, SessionTree, Snapshot};
use crate::provider::{ApiKind, Backend};

/// Output report format for `kvguard check` / `kvguard ci`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ReportFormat {
    #[default]
    Markdown,
    Json,
    Sarif,
    Junit,
}

/// Row ordering for `kvguard check` Markdown and JSON reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum CheckSort {
    #[default]
    Turn,
    Waste,
    Reuse,
}

/// Options of a check run.
#[derive(Debug, Clone, Default)]
pub struct CheckOptions {
    pub inputs: Vec<String>,
    pub min_hit_rate: Option<f64>,
    /// Fail when fewer than N requests are analyzed.
    pub min_requests: Option<usize>,
    pub fail_on_bust: bool,
    /// Fail when total prefix busts exceed this count.
    pub max_busts: Option<usize>,
    /// Fail when total estimated bust waste across the check exceeds this USD threshold.
    pub max_waste_usd: Option<f64>,
    /// Only analyze requests whose model ID matches this case-insensitive substring.
    pub model: Option<String>,
    /// Exclude requests whose model ID matches this case-insensitive substring.
    pub exclude_model: Option<String>,
    /// Keep only rows belonging to this session-tree branch label (case-insensitive).
    pub branch: Option<String>,
    /// Exclude rows belonging to this session-tree branch label (case-insensitive).
    pub exclude_branch: Option<String>,
    /// Sort per-row output (`turn`, `waste`, or `reuse`).
    pub sort: CheckSort,
    /// Cap per-row Markdown/JSON tables to the first N ordered rows while preserving overall totals.
    pub limit: Option<usize>,
    /// Only include busted turns in per-row Markdown/JSON tables while preserving totals.
    pub only_busts: bool,
    /// Omit per-row tables/diffs in Markdown and JSON output, keeping overall KPIs and verdict.
    pub summary_only: bool,
    /// Apply heal rules before analysis (simulates `kvguard --heal` against a local backend).
    pub heal: bool,
    /// Fail when any analyzed request required healing (`--heal`).
    pub fail_on_heal: bool,
    pub heal_options: HealOptions,
    pub api: Option<ApiKind>,
    pub chat_template: Option<PathBuf>,
}

/// One analyzed request.
#[derive(Debug, Clone)]
pub struct CheckRow {
    pub index: usize,
    pub source: String,
    pub branch: String,
    pub model: String,
    pub kind: MatchKind,
    pub heal_actions: Vec<String>,
    pub est_prompt_tokens: u64,
    pub est_reused_tokens: u64,
    /// Parent prefix size in tokens (denominator of the reuse rate); 0 for new branches.
    pub parent_prefix_tokens: u64,
    pub diagnosis: Option<Diagnosis>,
}

impl CheckRow {
    pub fn is_bust(&self) -> bool {
        self.diagnosis.is_some() || self.kind == MatchKind::Mutation
    }

    /// Estimated list-price cost of the invalidated prefix (5-minute cache write rate).
    pub fn est_waste_usd(&self) -> Option<f64> {
        let d = self.diagnosis.as_ref()?;
        let price = crate::pricing::price_for(&self.model)?;
        Some(crate::pricing::wasted_usd(
            price,
            d.invalidated_tokens as u64,
            false,
        ))
    }
}

/// Result of a check run.
#[derive(Debug, Clone)]
pub struct CheckReport {
    pub rows: Vec<CheckRow>,
}

impl CheckReport {
    pub fn busts(&self) -> usize {
        self.rows.iter().filter(|r| r.is_bust()).count()
    }

    /// Number of requests rewritten by heal rules during `--heal`.
    pub fn healed_requests(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| !r.heal_actions.is_empty())
            .count()
    }

    /// Share of parent-prefix tokens that stayed reusable (1.0 when nothing had a parent).
    pub fn reuse_rate(&self) -> f64 {
        let (reused, total) = self.rows.iter().fold((0u64, 0u64), |(r, t), row| {
            (
                r + row.est_reused_tokens.min(row.parent_prefix_tokens),
                t + row.parent_prefix_tokens,
            )
        });
        if total == 0 {
            1.0
        } else {
            reused as f64 / total as f64
        }
    }

    /// Total estimated USD wasted across all busted turns in this report.
    pub fn total_waste_usd(&self) -> f64 {
        self.rows.iter().filter_map(CheckRow::est_waste_usd).sum()
    }

    /// Process exit code for CI.
    pub fn exit_code(&self, opts: &CheckOptions) -> u8 {
        let busted = opts.fail_on_bust && self.busts() > 0;
        let healed = opts.fail_on_heal && self.healed_requests() > 0;
        let over_busts = opts.max_busts.is_some_and(|max| self.busts() > max);
        let below = opts.min_hit_rate.is_some_and(|min| self.reuse_rate() < min);
        let too_few = opts.min_requests.is_some_and(|min| self.rows.len() < min);
        let over_budget = opts
            .max_waste_usd
            .is_some_and(|max| self.total_waste_usd() > max);
        u8::from(busted || healed || over_busts || below || too_few || over_budget)
    }
}

/// A request loaded from disk.
#[derive(Debug, Clone)]
struct Input {
    source: String,
    api: ApiKind,
    body: Value,
}

/// Run the check over all inputs, in order.
pub fn run_check(opts: &CheckOptions) -> Result<CheckReport> {
    if opts.limit == Some(0) {
        bail!("--limit must be at least 1");
    }
    let mut inputs = load_inputs(&opts.inputs, opts.api)?;
    if let Some(pattern) = opts
        .model
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        inputs.retain(|input| {
            input
                .body
                .get("model")
                .and_then(Value::as_str)
                .is_some_and(|m| m.to_ascii_lowercase().contains(&pattern))
        });
        if inputs.is_empty() {
            bail!("no requests matched --model {pattern:?}");
        }
    }
    if let Some(excluded) = opts
        .exclude_model
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        inputs.retain(|input| {
            !input
                .body
                .get("model")
                .and_then(Value::as_str)
                .is_some_and(|m| m.to_ascii_lowercase().contains(&excluded))
        });
        if inputs.is_empty() {
            bail!("all requests excluded by --exclude-model {excluded:?}");
        }
    }
    if inputs.is_empty() {
        bail!("no requests found in {:?}", opts.inputs);
    }
    let jinja = opts
        .chat_template
        .as_deref()
        .map(JinjaVerifier::from_path)
        .transpose()?;
    let healer = Healer::new();
    let mut tree = SessionTree::new();
    let mut rows = Vec::with_capacity(inputs.len());

    for (index, input) in inputs.into_iter().enumerate() {
        let mut body = input.body;
        let heal_actions = if opts.heal {
            healer.apply_prefix_rules(
                input.api,
                Backend::LocalGeneric,
                &mut body,
                &opts.heal_options,
            )
        } else {
            Vec::new()
        };
        let snapshot = Snapshot::new(input.api, Arc::new(body));
        let outcome = tree.observe(snapshot.clone());
        let analysis = analyze(outcome.parent.as_ref(), &snapshot, jinja.as_ref());
        let parent_prefix_tokens = match (&analysis.diagnosis, outcome.kind) {
            (Some(d), _) => d.parent_tokens as u64,
            (None, MatchKind::NewBranch) => 0,
            (None, _) => analysis.est_reused_tokens,
        };
        rows.push(CheckRow {
            index: index + 1,
            source: input.source,
            branch: outcome.branch_label,
            model: snapshot.model.clone(),
            kind: outcome.kind,
            heal_actions,
            est_prompt_tokens: analysis.est_prompt_tokens,
            est_reused_tokens: analysis.est_reused_tokens,
            parent_prefix_tokens,
            diagnosis: analysis.diagnosis,
        });
    }
    if let Some(branch) = opts
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        rows.retain(|r| r.branch.eq_ignore_ascii_case(branch));
        if rows.is_empty() {
            bail!("no requests matched --branch {branch:?}");
        }
    }
    if let Some(excluded) = opts
        .exclude_branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        rows.retain(|r| !r.branch.eq_ignore_ascii_case(excluded));
        if rows.is_empty() {
            bail!("all requests excluded by --exclude-branch {excluded:?}");
        }
    }
    Ok(CheckReport { rows })
}

fn load_inputs(patterns: &[String], api_override: Option<ApiKind>) -> Result<Vec<Input>> {
    let mut inputs = Vec::new();
    for path in expand_paths(patterns)? {
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let is_jsonl = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));
        if !is_jsonl {
            let value: Value = serde_json::from_str(&raw)
                .with_context(|| format!("{} is not valid JSON", path.display()))?;
            inputs.push(to_input(name, value, api_override));
            continue;
        }
        for (line_no, line) in raw.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(line)
                .with_context(|| format!("{}:{} is not valid JSON", path.display(), line_no + 1))?;
            inputs.push(to_input(
                format!("{name}:{}", line_no + 1),
                value,
                api_override,
            ));
        }
    }
    Ok(inputs)
}

/// Options for `kvguard heal <INPUT>`.
#[derive(Debug, Clone, Default)]
pub struct HealCmdOptions {
    pub input: String,
    pub heal_options: HealOptions,
    pub api: Option<ApiKind>,
}

/// Result of canonicalizing a single request offline via `kvguard heal`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct HealOutcome {
    pub source: String,
    pub api: ApiKind,
    pub changed: bool,
    pub heal_actions: Vec<String>,
    pub request: Value,
}

/// Validate that `kvguard heal --in-place` targets a standalone `.json` file (no `:LINE` selector or `.jsonl`).
pub fn validate_in_place_target(spec: &str) -> Result<&Path> {
    let (file_str, line_opt) = split_source_location(spec);
    let path = Path::new(file_str);
    if line_opt.is_some()
        || path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
    {
        bail!("--in-place only supports standalone .json files, got {spec}");
    }
    Ok(path)
}

/// Apply kvguard's prefix healer offline to one `.json` file or `.jsonl:LINE` entry.
pub fn run_heal(opts: &HealCmdOptions) -> Result<HealOutcome> {
    let input = load_single_input(&opts.input, opts.api)?;
    let healer = Healer::new();
    let mut request = input.body;
    let heal_actions = healer.apply_prefix_rules(
        input.api,
        Backend::LocalGeneric,
        &mut request,
        &opts.heal_options,
    );
    Ok(HealOutcome {
        source: input.source,
        api: input.api,
        changed: !heal_actions.is_empty(),
        heal_actions,
        request,
    })
}

/// Format either the healed request payload alone or the full structured report as pretty JSON.
pub fn render_heal_output(outcome: &HealOutcome, report_json: bool) -> String {
    let mut rendered = if report_json {
        serde_json::to_string_pretty(outcome).expect("HealOutcome serializes")
    } else {
        serde_json::to_string_pretty(&outcome.request).expect("healed request serializes")
    };
    rendered.push('\n');
    rendered
}

/// Options for `kvguard diff <BEFORE> <AFTER>`.
#[derive(Debug, Clone, Default)]
pub struct DiffOptions {
    pub parent: String,
    pub current: String,
    pub heal: bool,
    pub heal_options: HealOptions,
    pub api: Option<ApiKind>,
    pub chat_template: Option<PathBuf>,
    pub min_hit_rate: Option<f64>,
}

/// Result of comparing two requests offline via `kvguard diff`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DiffOutcome {
    pub verdict: &'static str,
    pub busted: bool,
    pub parent_source: String,
    pub current_source: String,
    pub api: ApiKind,
    pub model: String,
    pub heal_actions: Vec<String>,
    pub est_prompt_tokens: u64,
    pub est_reused_tokens: u64,
    pub parent_tokens: u64,
    pub reuse_rate: f64,
    pub est_waste_5m_usd: Option<f64>,
    pub est_waste_1h_usd: Option<f64>,
    pub diagnosis: Option<Diagnosis>,
}

impl DiffOutcome {
    /// Returns true when `--heal` modified either payload.
    pub fn requires_heal(&self) -> bool {
        !self.heal_actions.is_empty()
    }

    /// Returns true when a bust occurred and estimated 5-minute waste exceeds `max_waste_usd`.
    pub fn exceeds_waste_budget(&self, max_waste_usd: Option<f64>) -> bool {
        self.busted && max_waste_usd.is_some_and(|max| self.est_waste_5m_usd.unwrap_or(0.0) > max)
    }

    /// Returns true when `reuse_rate` falls below `min_hit_rate`.
    pub fn below_min_hit_rate(&self, min_hit_rate: Option<f64>) -> bool {
        min_hit_rate.is_some_and(|min| self.reuse_rate < min)
    }
}

/// Compare two request payloads offline and diagnose any cache-prefix divergence.
pub fn run_diff(opts: &DiffOptions) -> Result<DiffOutcome> {
    if let Some(min_rate) = opts.min_hit_rate
        && (!min_rate.is_finite() || !(0.0..=1.0).contains(&min_rate))
    {
        bail!("--min-hit-rate must be between 0.0 and 1.0");
    }
    let parent_in = load_single_input(&opts.parent, opts.api)?;
    let curr_in = load_single_input(&opts.current, opts.api)?;
    let jinja = opts
        .chat_template
        .as_deref()
        .map(JinjaVerifier::from_path)
        .transpose()?;

    let healer = Healer::new();
    let mut parent_body = parent_in.body;
    let mut curr_body = curr_in.body;
    let mut heal_actions = Vec::new();
    if opts.heal {
        let p_acts = healer.apply_prefix_rules(
            parent_in.api,
            Backend::LocalGeneric,
            &mut parent_body,
            &opts.heal_options,
        );
        let c_acts = healer.apply_prefix_rules(
            curr_in.api,
            Backend::LocalGeneric,
            &mut curr_body,
            &opts.heal_options,
        );
        for act in p_acts.into_iter().chain(c_acts) {
            if !heal_actions.contains(&act) {
                heal_actions.push(act);
            }
        }
    }

    let parent_snap = Snapshot::new(parent_in.api, Arc::new(parent_body));
    let curr_snap = Snapshot::new(curr_in.api, Arc::new(curr_body));
    let analysis = analyze(Some(&parent_snap), &curr_snap, jinja.as_ref());
    let parent_tokens = match &analysis.diagnosis {
        Some(d) => d.parent_tokens as u64,
        None => analysis.est_reused_tokens,
    };
    let reuse_rate = if parent_tokens == 0 {
        1.0
    } else {
        (analysis.est_reused_tokens as f64 / parent_tokens as f64).clamp(0.0, 1.0)
    };
    let (est_waste_5m_usd, est_waste_1h_usd) = match (
        &analysis.diagnosis,
        crate::pricing::price_for(&curr_snap.model),
    ) {
        (Some(d), Some(price)) => (
            Some(crate::pricing::wasted_usd(
                price,
                d.invalidated_tokens as u64,
                false,
            )),
            Some(crate::pricing::wasted_usd(
                price,
                d.invalidated_tokens as u64,
                true,
            )),
        ),
        _ => (None, None),
    };
    let busted = analysis.diagnosis.is_some();
    let verdict = if busted {
        "bust"
    } else if !heal_actions.is_empty() {
        "healed"
    } else {
        "hit"
    };

    Ok(DiffOutcome {
        verdict,
        busted,
        parent_source: parent_in.source,
        current_source: curr_in.source,
        api: curr_in.api,
        model: curr_snap.model,
        heal_actions,
        est_prompt_tokens: analysis.est_prompt_tokens,
        est_reused_tokens: analysis.est_reused_tokens,
        parent_tokens,
        reuse_rate,
        est_waste_5m_usd,
        est_waste_1h_usd,
        diagnosis: analysis.diagnosis,
    })
}

/// Format a human-readable report for `kvguard diff`.
pub fn render_diff_human(outcome: &DiffOutcome) -> String {
    let mut out = String::new();
    let badge = match outcome.verdict {
        "bust" => "❌ BUST",
        "healed" => "⚡ HEALED",
        _ => "✅ HIT",
    };
    let _ = writeln!(
        out,
        "{badge} — {} -> {}",
        outcome.parent_source, outcome.current_source
    );
    let _ = writeln!(
        out,
        "Model: {} | Reused prefix: {} / {} tokens ({:.1}% reuse) | Total prompt: {} tokens",
        if outcome.model.is_empty() {
            "(unknown)"
        } else {
            &outcome.model
        },
        outcome.est_reused_tokens,
        outcome.parent_tokens,
        outcome.reuse_rate * 100.0,
        outcome.est_prompt_tokens,
    );
    if !outcome.heal_actions.is_empty() {
        let _ = writeln!(out, "Healed: {}", outcome.heal_actions.join(", "));
    }
    if let Some(d) = &outcome.diagnosis {
        let _ = writeln!(
            out,
            "Cause : {} at `{}` (token ~#{}; {} invalidated)",
            d.kind.label(),
            d.json_path,
            d.divergence_token,
            d.invalidated_tokens,
        );
        let _ = writeln!(out, "- Before: {}", single_line(&d.old_value));
        let _ = writeln!(out, "+ After : {}", single_line(&d.new_value));
        if let (Some(w5), Some(w1h)) = (outcome.est_waste_5m_usd, outcome.est_waste_1h_usd) {
            let _ = writeln!(
                out,
                "Est. bust waste: ${w5:.4} (5m write) | ${w1h:.4} (1h write)",
            );
        }
    }
    out
}

/// Format a machine-readable JSON report for `kvguard diff --json`.
pub fn render_diff_json(outcome: &DiffOutcome) -> String {
    serde_json::to_string_pretty(outcome).expect("DiffOutcome serializes")
}

/// Format a GitHub-Flavored Markdown report for `kvguard diff --format markdown`.
pub fn render_diff_markdown(outcome: &DiffOutcome) -> String {
    let mut out = String::new();
    let badge = match outcome.verdict {
        "bust" => "❌ BUST",
        "healed" => "⚡ HEALED",
        _ => "✅ HIT",
    };
    let model = if outcome.model.is_empty() {
        "(unknown)"
    } else {
        &outcome.model
    };
    let _ = writeln!(
        out,
        "### kvguard diff: {badge} (`{}` -> `{}`)\n",
        outcome.parent_source, outcome.current_source
    );
    out.push_str("| metric | value |\n|---|---|\n");
    let _ = writeln!(out, "| model | `{model}` |");
    let _ = writeln!(
        out,
        "| reused / parent tokens | {} / {} ({:.1}% reuse; total prompt: {}) |",
        outcome.est_reused_tokens,
        outcome.parent_tokens,
        outcome.reuse_rate * 100.0,
        outcome.est_prompt_tokens
    );
    if !outcome.heal_actions.is_empty() {
        let _ = writeln!(out, "| healed | {} |", outcome.heal_actions.join(", "));
    }
    if let (Some(w5), Some(w1h)) = (outcome.est_waste_5m_usd, outcome.est_waste_1h_usd) {
        let _ = writeln!(
            out,
            "| est. bust waste | ${w5:.4} (5m write) / ${w1h:.4} (1h write) |"
        );
    }
    if let Some(d) = &outcome.diagnosis {
        let _ = write!(
            out,
            "\n**Root cause:** {} at `{}` (token ~#{}; ~{} invalidated)\n\n```diff\n- {}\n+ {}\n```\n",
            d.kind.label(),
            d.json_path,
            d.divergence_token,
            d.invalidated_tokens,
            single_line(&d.old_value),
            single_line(&d.new_value),
        );
    }
    out
}

fn load_single_input(spec: &str, api_override: Option<ApiKind>) -> Result<Input> {
    let (file_str, line_opt) = split_source_location(spec);
    let path = Path::new(file_str);
    if !path.is_file() {
        bail!("{file_str} is not a file");
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );

    if let Some(target_line) = line_opt {
        let line = raw.lines().nth(target_line - 1).ok_or_else(|| {
            anyhow::anyhow!("{}: line {} out of range", path.display(), target_line)
        })?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            bail!("{}: line {} is empty", path.display(), target_line);
        }
        let value: Value = serde_json::from_str(trimmed)
            .with_context(|| format!("{}:{} is not valid JSON", path.display(), target_line))?;
        return Ok(to_input(
            format!("{name}:{target_line}"),
            value,
            api_override,
        ));
    }

    let is_jsonl = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));
    if is_jsonl {
        for (idx, line) in raw.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(line)
                .with_context(|| format!("{}:{} is not valid JSON", path.display(), idx + 1))?;
            return Ok(to_input(format!("{name}:{}", idx + 1), value, api_override));
        }
        bail!("no JSON entries found in {}", path.display());
    }

    let value: Value = serde_json::from_str(&raw)
        .with_context(|| format!("{} is not valid JSON", path.display()))?;
    Ok(to_input(name, value, api_override))
}

/// Accept either a bare request body or a `{"path": ..., "request": {...}}` record.
fn to_input(source: String, value: Value, api_override: Option<ApiKind>) -> Input {
    let path_api = value
        .get("path")
        .and_then(Value::as_str)
        .and_then(ApiKind::from_path);
    let body = match value.get("request") {
        Some(request) if request.is_object() => request.clone(),
        _ => value,
    };
    let api = api_override
        .or(path_api)
        .unwrap_or_else(|| ApiKind::guess_from_body(&body));
    Input { source, api, body }
}

/// Expand glob patterns ourselves (PowerShell and cmd do not), keeping argument order.
fn expand_paths(patterns: &[String]) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for pattern in patterns {
        if pattern.contains(['*', '?', '[']) {
            let mut matched: Vec<PathBuf> = glob::glob(pattern)
                .with_context(|| format!("invalid glob {pattern}"))?
                .filter_map(Result::ok)
                .filter(|p| p.is_file())
                .collect();
            matched.sort();
            if matched.is_empty() {
                bail!("no files match {pattern}");
            }
            paths.extend(matched);
        } else {
            let path = Path::new(pattern).to_path_buf();
            if !path.is_file() {
                bail!("{pattern} is not a file");
            }
            paths.push(path);
        }
    }
    Ok(paths)
}

fn row_reuse_ratio(row: &CheckRow) -> f64 {
    if row.parent_prefix_tokens == 0 {
        1.0
    } else {
        (row.est_reused_tokens.min(row.parent_prefix_tokens) as f64)
            / (row.parent_prefix_tokens as f64)
    }
}

fn ordered_rows<'a>(report: &'a CheckReport, opts: &CheckOptions) -> Vec<&'a CheckRow> {
    let mut rows: Vec<&CheckRow> = report
        .rows
        .iter()
        .filter(|r| !opts.only_busts || r.is_bust())
        .collect();
    match opts.sort {
        CheckSort::Turn => rows.sort_by_key(|r| r.index),
        CheckSort::Waste => rows.sort_by(|a, b| {
            b.est_waste_usd()
                .unwrap_or(0.0)
                .partial_cmp(&a.est_waste_usd().unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.index.cmp(&b.index))
        }),
        CheckSort::Reuse => rows.sort_by(|a, b| {
            row_reuse_ratio(a)
                .partial_cmp(&row_reuse_ratio(b))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.index.cmp(&b.index))
        }),
    }
    if let Some(limit) = opts.limit {
        rows.truncate(limit);
    }
    rows
}

/// Markdown report for stdout / GitHub job summaries.
pub fn render_markdown(report: &CheckReport, opts: &CheckOptions) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "## kvguard check — {} requests, {} bust(s), prefix reuse {:.1}%\n",
        report.rows.len(),
        report.busts(),
        report.reuse_rate() * 100.0
    );
    if opts.summary_only {
        let _ = writeln!(out, "- Requests: {}", report.rows.len());
        let _ = writeln!(out, "- Busts: {}", report.busts());
        let _ = writeln!(out, "- Healed: {}", report.healed_requests());
        let _ = writeln!(out, "- Prefix reuse: {:.1}%", report.reuse_rate() * 100.0);
        let _ = writeln!(
            out,
            "- Estimated bust waste: ${:.4}",
            report.total_waste_usd()
        );
        out.push_str(&result_line(report, opts));
        return out;
    }
    out.push_str(
        "| # | source | branch | verdict | reused / parent prefix (est. tokens) | root cause |\n",
    );
    out.push_str("|---|---|---|---|---|---|\n");
    for row in ordered_rows(report, opts) {
        let _ = writeln!(
            out,
            "| {} | `{}` | {} | {} | {} | {} |",
            row.index,
            row.source,
            row.branch,
            verdict(row),
            reuse_cell(row),
            cause_cell(row)
        );
    }
    for row in report.rows.iter().filter(|r| r.is_bust()) {
        let Some(d) = &row.diagnosis else { continue };
        let _ = write!(
            out,
            "\n### #{} `{}` — {} at `{}`\n\n\
             Divergence at token ~#{} of ~{} (o200k estimate); ~{} tokens invalidated{}.\n\n\
             ```diff\n- {}\n+ {}\n```\n",
            row.index,
            row.source,
            d.kind.label(),
            d.json_path,
            d.divergence_token,
            d.parent_tokens,
            d.invalidated_tokens,
            row.est_waste_usd()
                .map(|usd| format!(" (≈ ${usd:.4} at list price per occurrence)"))
                .unwrap_or_default(),
            single_line(&d.parent_excerpt),
            single_line(&d.current_excerpt),
        );
    }
    if report.busts() > 0 {
        out.push_str("\n`⟦` marks the first byte that differs; `⏎` is a newline.\n");
    }
    out.push_str(&result_line(report, opts));
    out
}

/// Machine-readable JSON report for `kvguard check --format json`.
pub fn render_json(report: &CheckReport, opts: &CheckOptions) -> String {
    let rows: Vec<Value> = if opts.summary_only {
        Vec::new()
    } else {
        ordered_rows(report, opts)
            .into_iter()
            .map(|row| {
                let kind = match row.kind {
                    MatchKind::NewBranch => "new_branch",
                    MatchKind::Mutation => "mutation",
                    MatchKind::Continuation if row.heal_actions.is_empty() => "hit",
                    MatchKind::Continuation => "healed",
                };
                let diagnosis = row.diagnosis.as_ref().map(|d| {
                    json!({
                        "kind": d.kind.label(),
                        "json_path": d.json_path,
                        "divergence_token": d.divergence_token,
                        "parent_tokens": d.parent_tokens,
                        "invalidated_tokens": d.invalidated_tokens,
                    })
                });
                json!({
                    "index": row.index,
                    "source": row.source,
                    "branch": row.branch,
                    "model": row.model,
                    "kind": kind,
                    "busted": row.is_bust(),
                    "heal_actions": row.heal_actions,
                    "est_prompt_tokens": row.est_prompt_tokens,
                    "est_reused_tokens": row.est_reused_tokens,
                    "parent_prefix_tokens": row.parent_prefix_tokens,
                    "est_waste_usd": row.est_waste_usd(),
                    "diagnosis": diagnosis,
                })
            })
            .collect()
    };
    let exit_code = report.exit_code(opts);
    let doc = json!({
        "requests": report.rows.len(),
        "min_requests": opts.min_requests,
        "busts": report.busts(),
        "healed": report.healed_requests(),
        "max_busts": opts.max_busts,
        "reuse_rate": report.reuse_rate(),
        "est_waste_usd": report.total_waste_usd(),
        "max_waste_usd": opts.max_waste_usd,
        "model": opts.model,
        "summary_only": opts.summary_only,
        "passed": exit_code == 0,
        "exit_code": exit_code,
        "rows": rows,
    });
    let mut rendered = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string());
    rendered.push('\n');
    rendered
}

fn sarif_physical_location(source: &str) -> Value {
    let (uri, line) = split_source_location(source);
    match line {
        Some(start_line) => json!({
            "artifactLocation": { "uri": uri },
            "region": { "startLine": start_line }
        }),
        None => json!({
            "artifactLocation": { "uri": uri }
        }),
    }
}

fn sarif_envelope(results: Vec<Value>, execution_successful: bool) -> String {
    let sarif = json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": {
                "driver": {
                    "name": "kvguard",
                    "version": env!("CARGO_PKG_VERSION"),
                    "rules": [{
                        "id": "KVGUARD001",
                        "name": "prompt-prefix-bust",
                        "shortDescription": { "text": "Prompt or KV cache prefix invalidated" },
                        "defaultConfiguration": { "level": "error" }
                    }]
                }
            },
            "invocations": [{ "executionSuccessful": execution_successful }],
            "results": results
        }]
    });
    let mut rendered = serde_json::to_string_pretty(&sarif).unwrap_or_else(|_| "{}".to_string());
    rendered.push('\n');
    rendered
}

/// SARIF 2.1.0 report for code-scanning integrations (`kvguard check --format sarif`).
pub fn render_sarif(report: &CheckReport, opts: &CheckOptions) -> String {
    let results: Vec<Value> = report
        .rows
        .iter()
        .filter(|row| row.is_bust())
        .map(|row| {
            let message = match &row.diagnosis {
                Some(d) => format!(
                    "{} at `{}` (~{} tokens invalidated)",
                    d.kind.label(),
                    d.json_path,
                    d.invalidated_tokens
                ),
                None => format!(
                    "prompt prefix mutated in request #{} ({})",
                    row.index, row.source
                ),
            };
            let properties = match &row.diagnosis {
                Some(d) => json!({
                    "kind": d.kind.label(),
                    "json_path": d.json_path,
                    "divergence_token": d.divergence_token,
                    "invalidated_tokens": d.invalidated_tokens,
                    "model": row.model,
                    "est_waste_usd": row.est_waste_usd(),
                }),
                None => json!({
                    "kind": "prefix_mutation",
                    "model": row.model,
                    "est_waste_usd": row.est_waste_usd(),
                }),
            };
            json!({
                "ruleId": "KVGUARD001",
                "level": "error",
                "message": { "text": message },
                "locations": [{ "physicalLocation": sarif_physical_location(&row.source) }],
                "properties": properties
            })
        })
        .collect();

    sarif_envelope(results, report.exit_code(opts) == 0)
}

/// SARIF 2.1.0 report for a pairwise diff (`kvguard diff --format sarif`).
pub fn render_diff_sarif(outcome: &DiffOutcome) -> String {
    let results = if outcome.busted {
        let message = match &outcome.diagnosis {
            Some(d) => format!(
                "{} at `{}` (~{} tokens invalidated between `{}` and `{}`)",
                d.kind.label(),
                d.json_path,
                d.invalidated_tokens,
                outcome.parent_source,
                outcome.current_source,
            ),
            None => format!(
                "prompt prefix busted between `{}` and `{}`",
                outcome.parent_source, outcome.current_source
            ),
        };
        let properties = match &outcome.diagnosis {
            Some(d) => json!({
                "parent_source": outcome.parent_source,
                "kind": d.kind.label(),
                "json_path": d.json_path,
                "divergence_token": d.divergence_token,
                "invalidated_tokens": d.invalidated_tokens,
                "model": outcome.model,
                "est_waste_5m_usd": outcome.est_waste_5m_usd,
                "est_waste_1h_usd": outcome.est_waste_1h_usd,
            }),
            None => json!({
                "parent_source": outcome.parent_source,
                "kind": "prefix_mutation",
                "model": outcome.model,
                "est_waste_5m_usd": outcome.est_waste_5m_usd,
                "est_waste_1h_usd": outcome.est_waste_1h_usd,
            }),
        };
        vec![json!({
            "ruleId": "KVGUARD001",
            "level": "error",
            "message": { "text": message },
            "locations": [{ "physicalLocation": sarif_physical_location(&outcome.current_source) }],
            "properties": properties
        })]
    } else {
        Vec::new()
    };

    sarif_envelope(results, !outcome.busted)
}

/// JUnit XML report for CI test-result dashboards (`kvguard diff --format junit`).
pub fn render_diff_junit(outcome: &DiffOutcome) -> String {
    let mut out = String::new();
    let failures = usize::from(outcome.busted);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(out, "<testsuites tests=\"1\" failures=\"{failures}\">");
    let _ = writeln!(
        out,
        "  <testsuite name=\"kvguard.diff\" tests=\"1\" failures=\"{failures}\">"
    );
    let name = format!("{} -> {}", outcome.parent_source, outcome.current_source);
    if outcome.busted {
        let _ = writeln!(
            out,
            "    <testcase name=\"{}\" classname=\"kvguard.diff\">",
            xml_escape(&name)
        );
        let fallback = format!(
            "prompt prefix mutated between {} and {}",
            outcome.parent_source, outcome.current_source
        );
        append_junit_failure(
            &mut out,
            outcome.diagnosis.as_ref(),
            outcome.est_waste_5m_usd,
            &fallback,
        );
        out.push_str("    </testcase>\n");
    } else {
        let _ = writeln!(
            out,
            "    <testcase name=\"{}\" classname=\"kvguard.diff\"/>",
            xml_escape(&name)
        );
    }
    out.push_str("  </testsuite>\n</testsuites>\n");
    out
}

/// JUnit XML report for CI test-result dashboards (`kvguard check --format junit`).
pub fn render_junit(report: &CheckReport, opts: &CheckOptions) -> String {
    let mut out = String::new();
    let failures = report.busts();
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(
        out,
        "<testsuites tests=\"{}\" failures=\"{failures}\">",
        report.rows.len()
    );
    let _ = writeln!(
        out,
        "  <testsuite name=\"kvguard.check\" tests=\"{}\" failures=\"{failures}\">",
        report.rows.len()
    );
    for row in report
        .rows
        .iter()
        .filter(|r| !opts.only_busts || r.is_bust())
    {
        let name = format!("#{} {}", row.index, row.source);
        if row.is_bust() {
            let _ = writeln!(
                out,
                "    <testcase name=\"{}\" classname=\"kvguard.check\">",
                xml_escape(&name)
            );
            let fallback = format!("prompt prefix mutated in {} ({})", row.branch, row.source);
            append_junit_failure(
                &mut out,
                row.diagnosis.as_ref(),
                row.est_waste_usd(),
                &fallback,
            );
            out.push_str("    </testcase>\n");
        } else {
            let _ = writeln!(
                out,
                "    <testcase name=\"{}\" classname=\"kvguard.check\"/>",
                xml_escape(&name)
            );
        }
    }
    out.push_str("  </testsuite>\n</testsuites>\n");
    out
}

fn append_junit_failure(
    out: &mut String,
    diagnosis: Option<&Diagnosis>,
    waste_usd: Option<f64>,
    fallback_msg: &str,
) {
    match diagnosis {
        Some(d) => {
            let kind = d.kind.label();
            let msg = format!(
                "{} at {} (~{} tokens invalidated)",
                kind, d.json_path, d.invalidated_tokens
            );
            let waste_note = waste_usd
                .map(|usd| format!(" (est. waste ${usd:.4})"))
                .unwrap_or_default();
            let body = format!(
                "Divergence at token ~#{}/{} at {}{}\n- {}\n+ {}",
                d.divergence_token,
                d.parent_tokens,
                d.json_path,
                waste_note,
                single_line(&d.parent_excerpt),
                single_line(&d.current_excerpt)
            );
            let _ = writeln!(
                out,
                "      <failure type=\"{}\" message=\"{}\">{}</failure>",
                xml_escape(kind),
                xml_escape(&msg),
                xml_escape(&body)
            );
        }
        None => {
            let _ = writeln!(
                out,
                "      <failure type=\"prefix_mutation\" message=\"{}\"/>",
                xml_escape(fallback_msg)
            );
        }
    }
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn split_source_location(source: &str) -> (&str, Option<usize>) {
    if let Some((uri, line_str)) = source.rsplit_once(':')
        && let Ok(line) = line_str.parse::<usize>()
        && line >= 1
    {
        return (uri, Some(line));
    }
    (source, None)
}

/// Final PASS/FAIL line, so a non-zero exit code is never a surprise.
fn result_line(report: &CheckReport, opts: &CheckOptions) -> String {
    let mut reasons = Vec::new();
    if opts.fail_on_bust && report.busts() > 0 {
        reasons.push(format!("{} bust(s) with --fail-on-bust", report.busts()));
    }
    if opts.fail_on_heal && report.healed_requests() > 0 {
        reasons.push(format!(
            "{} healed request(s) with --fail-on-heal",
            report.healed_requests()
        ));
    }
    if let Some(max) = opts.max_busts.filter(|max| report.busts() > *max) {
        reasons.push(format!(
            "{} bust(s) exceeds --max-busts {max}",
            report.busts()
        ));
    }
    if let Some(min) = opts.min_hit_rate.filter(|min| report.reuse_rate() < *min) {
        reasons.push(format!(
            "prefix reuse {:.1}% below --min-hit-rate {:.1}%",
            report.reuse_rate() * 100.0,
            min * 100.0
        ));
    }
    if let Some(min) = opts.min_requests.filter(|min| report.rows.len() < *min) {
        reasons.push(format!(
            "only {} request(s) analyzed, below --min-requests {min}",
            report.rows.len()
        ));
    }
    let total_waste = report.total_waste_usd();
    if let Some(max) = opts.max_waste_usd.filter(|max| total_waste > *max) {
        reasons.push(format!(
            "estimated bust waste ${total_waste:.4} exceeds --max-waste-usd ${max:.4}"
        ));
    }
    if reasons.is_empty() {
        "\n**Result: PASS** (exit 0)\n".to_string()
    } else {
        format!(
            "\n**Result: FAIL** — {} (exit {})\n",
            reasons.join("; "),
            report.exit_code(opts)
        )
    }
}

fn verdict(row: &CheckRow) -> String {
    match (&row.diagnosis, row.kind) {
        (Some(d), _) => format!("❌ BUST @ tok ~#{}", d.divergence_token),
        (None, MatchKind::Mutation) => "❌ BUST".to_string(),
        (None, MatchKind::NewBranch) => "◆ new branch".to_string(),
        (None, MatchKind::Continuation) if row.heal_actions.is_empty() => "✅ hit".to_string(),
        (None, MatchKind::Continuation) => "⚡ healed".to_string(),
    }
}

fn reuse_cell(row: &CheckRow) -> String {
    if row.kind == MatchKind::NewBranch {
        "–".to_string()
    } else {
        format!("{} / {}", row.est_reused_tokens, row.parent_prefix_tokens)
    }
}

fn cause_cell(row: &CheckRow) -> String {
    match &row.diagnosis {
        Some(d) => format!("{} at `{}`", d.kind.label(), d.json_path),
        None if !row.heal_actions.is_empty() => row.heal_actions.join(", "),
        None => String::new(),
    }
}

fn single_line(text: &str) -> String {
    text.replace(['\n', '\r'], "⏎")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn record_wrapper_and_path_set_api() {
        let input = to_input(
            "x".into(),
            json!({"path": "/v1/chat/completions", "request": {"messages": []}}),
            None,
        );
        assert_eq!(input.api, ApiKind::OpenAiChat);
        assert_eq!(input.body, json!({"messages": []}));
    }

    #[test]
    fn exit_code_respects_flags() {
        let report = CheckReport { rows: Vec::new() };
        let opts = CheckOptions {
            min_hit_rate: Some(0.95),
            fail_on_bust: true,
            ..CheckOptions::default()
        };
        assert_eq!(report.exit_code(&opts), 0);
    }

    #[test]
    fn json_and_sarif_renderers_emit_valid_structured_reports() {
        use crate::diff::{Diagnosis, MutationKind};
        let report = CheckReport {
            rows: vec![
                CheckRow {
                    index: 1,
                    source: "trace.jsonl:1".into(),
                    branch: "main".into(),
                    model: "gemini-2.5-flash-lite".into(),
                    kind: MatchKind::NewBranch,
                    heal_actions: vec![],
                    est_prompt_tokens: 1200,
                    est_reused_tokens: 0,
                    parent_prefix_tokens: 0,
                    diagnosis: None,
                },
                CheckRow {
                    index: 2,
                    source: "trace.jsonl:2".into(),
                    branch: "main".into(),
                    model: "gemini-2.5-flash-lite".into(),
                    kind: MatchKind::Mutation,
                    heal_actions: vec![],
                    est_prompt_tokens: 1200,
                    est_reused_tokens: 200,
                    parent_prefix_tokens: 1200,
                    diagnosis: Some(Diagnosis {
                        kind: MutationKind::HistoricalMessageMutated,
                        json_path: "messages[1].content".into(),
                        old_value: "\"a\"".into(),
                        new_value: "\"b\"".into(),
                        divergence_byte: 42,
                        divergence_token: 200,
                        parent_tokens: 1200,
                        invalidated_tokens: 1000,
                        parent_excerpt: "a".into(),
                        current_excerpt: "b".into(),
                        parent_window: vec!["a".into()],
                        current_window: vec!["b".into()],
                        exact_tokens: false,
                    }),
                },
            ],
        };
        let opts = CheckOptions {
            fail_on_bust: true,
            ..CheckOptions::default()
        };
        let json_doc: Value = serde_json::from_str(&render_json(&report, &opts)).unwrap();
        assert_eq!(json_doc["busts"], 1);
        assert_eq!(json_doc["passed"], false);
        assert_eq!(json_doc["exit_code"], 1);

        let sarif_doc: Value = serde_json::from_str(&render_sarif(&report, &opts)).unwrap();
        assert_eq!(sarif_doc["version"], "2.1.0");
        assert_eq!(sarif_doc["runs"][0]["results"][0]["ruleId"], "KVGUARD001");
        assert_eq!(
            sarif_doc["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["artifactLocation"]
                ["uri"],
            "trace.jsonl"
        );
        assert_eq!(
            sarif_doc["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["region"]["startLine"],
            2
        );

        let junit = render_junit(&report, &opts);
        assert!(junit.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
        assert!(junit.contains("tests=\"2\" failures=\"1\""));
        assert!(
            junit.contains("<testcase name=\"#1 trace.jsonl:1\" classname=\"kvguard.check\"/>")
        );
        assert!(junit.contains("<failure type=\"history message mutated\""));
        assert!(junit.contains("Divergence at token ~#200/1200 at messages[1].content"));
        assert!(junit.contains("- a\n+ b</failure>"));

        let summary_opts = CheckOptions {
            fail_on_bust: true,
            summary_only: true,
            only_busts: true,
            ..CheckOptions::default()
        };
        let md_summary = render_markdown(&report, &summary_opts);
        assert!(md_summary.contains("- Requests: 2"));
        assert!(md_summary.contains("- Busts: 1"));
        assert!(md_summary.contains("**Result: FAIL**"));
        assert!(!md_summary.contains("| # | source |"));

        let json_summary: Value =
            serde_json::from_str(&render_json(&report, &summary_opts)).unwrap();
        assert_eq!(json_summary["summary_only"], true);
        assert_eq!(json_summary["requests"], 2);
        assert_eq!(json_summary["busts"], 1);
        assert_eq!(json_summary["rows"].as_array().unwrap().len(), 0);

        let junit_busts_only = render_junit(&report, &summary_opts);
        assert!(junit_busts_only.contains("tests=\"2\" failures=\"1\""));
        assert!(!junit_busts_only.contains("#1 trace.jsonl:1"));
        assert!(junit_busts_only.contains("#2 trace.jsonl:2"));
    }

    #[test]
    fn junit_renderer_escapes_xml_special_chars() {
        assert_eq!(
            xml_escape("a&b<c>\"d\"'e'"),
            "a&amp;b&lt;c&gt;&quot;d&quot;&apos;e&apos;"
        );
    }

    #[test]
    fn run_diff_detects_bust_heals_and_supports_jsonl_line_selectors() {
        let trace = std::env::temp_dir().join(format!("kvguard-diff-{}.jsonl", std::process::id()));
        let turn1 = json!({
            "model": "claude-sonnet-4-5",
            "system": "You are helpful.",
            "tools": [
                {"name": "beta", "description": "b", "input_schema": {"type": "object"}},
                {"name": "alpha", "description": "a", "input_schema": {"type": "object"}}
            ],
            "messages": [{"role": "user", "content": "Hello"}]
        });
        let turn2_shuffled = json!({
            "model": "claude-sonnet-4-5",
            "system": "You are helpful.",
            "tools": [
                {"name": "alpha", "description": "a", "input_schema": {"type": "object"}},
                {"name": "beta", "description": "b", "input_schema": {"type": "object"}}
            ],
            "messages": [
                {"role": "user", "content": "Hello"},
                {"role": "assistant", "content": "Hi"},
                {"role": "user", "content": "Next"}
            ]
        });
        let contents = format!("{turn1}\n{turn2_shuffled}\n");
        std::fs::write(&trace, contents).expect("write trace");

        let spec1 = format!("{}:1", trace.display());
        let spec2 = format!("{}:2", trace.display());

        let busted = run_diff(&DiffOptions {
            parent: spec1.clone(),
            current: spec2.clone(),
            ..DiffOptions::default()
        })
        .expect("diff bust");
        assert!(busted.busted);
        assert_eq!(busted.verdict, "bust");
        assert!(render_diff_human(&busted).contains("BUST"));
        let parsed: Value = serde_json::from_str(&render_diff_json(&busted)).expect("json");
        assert_eq!(parsed["verdict"], "bust");

        let healed = run_diff(&DiffOptions {
            parent: spec1,
            current: spec2,
            heal: true,
            ..DiffOptions::default()
        })
        .expect("diff heal");
        assert!(!healed.busted);
        assert_eq!(healed.verdict, "healed");
        assert!(!healed.heal_actions.is_empty());
        let _ = std::fs::remove_file(&trace);
    }

    #[test]
    fn run_heal_canonicalizes_tools_and_renders_json() {
        let req_path =
            std::env::temp_dir().join(format!("kvguard-heal-{}.json", std::process::id()));
        let raw_req = json!({
            "model": "claude-sonnet-4-5",
            "system": "You are helpful.",
            "tools": [
                {"name": "zeta", "description": "z", "input_schema": {"type": "object"}},
                {"name": "alpha", "description": "a", "input_schema": {"type": "object"}}
            ],
            "messages": [{"role": "user", "content": "Hello"}]
        });
        std::fs::write(&req_path, serde_json::to_string_pretty(&raw_req).unwrap()).unwrap();

        let outcome = run_heal(&HealCmdOptions {
            input: req_path.display().to_string(),
            ..HealCmdOptions::default()
        })
        .expect("run_heal");
        assert!(outcome.changed);
        assert!(!outcome.heal_actions.is_empty());
        assert_eq!(outcome.request["tools"][0]["name"], "alpha");
        assert_eq!(outcome.request["tools"][1]["name"], "zeta");

        let report: Value = serde_json::from_str(&render_heal_output(&outcome, true)).unwrap();
        assert_eq!(report["changed"], true);
        assert_eq!(report["request"]["tools"][0]["name"], "alpha");

        let raw_out: Value = serde_json::from_str(&render_heal_output(&outcome, false)).unwrap();
        assert!(raw_out.get("heal_actions").is_none());
        assert_eq!(raw_out["tools"][0]["name"], "alpha");
        let _ = std::fs::remove_file(&req_path);
    }

    #[test]
    fn max_waste_usd_gate_fails_only_when_budget_exceeded() {
        let trace =
            std::env::temp_dir().join(format!("kvguard-budget-{}.jsonl", std::process::id()));
        let turn1 = json!({
            "model": "claude-sonnet-4-5",
            "system": "You are helpful and verbose. ".repeat(200),
            "messages": [{"role": "user", "content": "Hello"}]
        });
        let turn2 = json!({
            "model": "claude-sonnet-4-5",
            "system": "You are helpful and changed. ".repeat(200),
            "messages": [
                {"role": "user", "content": "Hello"},
                {"role": "assistant", "content": "Hi"},
                {"role": "user", "content": "Next"}
            ]
        });
        std::fs::write(&trace, format!("{turn1}\n{turn2}\n")).unwrap();

        let pass_opts = CheckOptions {
            inputs: vec![trace.display().to_string()],
            max_waste_usd: Some(5.0),
            ..CheckOptions::default()
        };
        let report = run_check(&pass_opts).expect("check");
        assert!(report.total_waste_usd() > 0.0);
        assert_eq!(report.exit_code(&pass_opts), 0);

        let fail_opts = CheckOptions {
            inputs: vec![trace.display().to_string()],
            max_waste_usd: Some(0.0001),
            ..CheckOptions::default()
        };
        assert_eq!(report.exit_code(&fail_opts), 1);
        assert!(render_markdown(&report, &fail_opts).contains("--max-waste-usd"));

        let parsed: Value = serde_json::from_str(&render_json(&report, &fail_opts)).unwrap();
        assert_eq!(parsed["passed"], false);
        assert!(parsed["est_waste_usd"].as_f64().unwrap() > 0.0001);
        assert_eq!(parsed["max_waste_usd"], 0.0001);

        let filtered_opts = CheckOptions {
            inputs: vec![trace.display().to_string()],
            only_busts: true,
            ..CheckOptions::default()
        };
        let filtered_json: Value =
            serde_json::from_str(&render_json(&report, &filtered_opts)).unwrap();
        assert_eq!(filtered_json["requests"], 2);
        assert_eq!(filtered_json["busts"], 1);
        assert_eq!(filtered_json["rows"].as_array().unwrap().len(), 1);
        assert_eq!(filtered_json["rows"][0]["busted"], true);

        let md_filtered = render_markdown(&report, &filtered_opts);
        assert!(!md_filtered.contains("🆕 new branch"));

        let diff = run_diff(&DiffOptions {
            parent: format!("{}:1", trace.display()),
            current: format!("{}:2", trace.display()),
            ..DiffOptions::default()
        })
        .expect("diff");
        assert!(diff.exceeds_waste_budget(Some(0.0001)));
        assert!(!diff.exceeds_waste_budget(Some(5.0)));

        let md_diff = render_diff_markdown(&diff);
        assert!(md_diff.contains("### kvguard diff: ❌ BUST"));
        assert!(md_diff.contains("| model | `claude-sonnet-4-5` |"));
        assert!(md_diff.contains("```diff"));

        let sarif_bust: Value = serde_json::from_str(&render_diff_sarif(&diff)).unwrap();
        assert_eq!(sarif_bust["version"], "2.1.0");
        assert_eq!(
            sarif_bust["runs"][0]["invocations"][0]["executionSuccessful"],
            false
        );
        assert_eq!(sarif_bust["runs"][0]["results"][0]["ruleId"], "KVGUARD001");
        assert_eq!(
            sarif_bust["runs"][0]["results"][0]["properties"]["model"],
            "claude-sonnet-4-5"
        );
        assert!(
            sarif_bust["runs"][0]["results"][0]["properties"]["invalidated_tokens"]
                .as_u64()
                .unwrap()
                > 0
        );

        let check_sarif: Value = serde_json::from_str(&render_sarif(&report, &fail_opts)).unwrap();
        assert_eq!(
            check_sarif["runs"][0]["results"][0]["properties"]["kind"],
            "system prompt changed"
        );

        let hit_diff = run_diff(&DiffOptions {
            parent: format!("{}:1", trace.display()),
            current: format!("{}:1", trace.display()),
            ..DiffOptions::default()
        })
        .expect("hit diff");
        let sarif_hit: Value = serde_json::from_str(&render_diff_sarif(&hit_diff)).unwrap();
        assert_eq!(
            sarif_hit["runs"][0]["invocations"][0]["executionSuccessful"],
            true
        );
        assert_eq!(sarif_hit["runs"][0]["results"].as_array().unwrap().len(), 0);

        let allow_one_bust = CheckOptions {
            inputs: vec![trace.display().to_string()],
            max_busts: Some(1),
            model: Some("CLAUDE-SONNET".to_string()),
            ..CheckOptions::default()
        };
        let filtered_check = run_check(&allow_one_bust).expect("filtered check");
        assert_eq!(filtered_check.rows.len(), 2);
        assert_eq!(filtered_check.busts(), 1);
        assert_eq!(filtered_check.exit_code(&allow_one_bust), 0);

        let allow_zero_busts = CheckOptions {
            max_busts: Some(0),
            ..allow_one_bust.clone()
        };
        assert_eq!(filtered_check.exit_code(&allow_zero_busts), 1);
        assert!(render_markdown(&filtered_check, &allow_zero_busts).contains("--max-busts 0"));
        let max_bust_json: Value =
            serde_json::from_str(&render_json(&filtered_check, &allow_zero_busts)).unwrap();
        assert_eq!(max_bust_json["max_busts"], 0);
        assert_eq!(max_bust_json["passed"], false);

        let missing_model = CheckOptions {
            inputs: vec![trace.display().to_string()],
            model: Some("nonexistent-model".to_string()),
            ..CheckOptions::default()
        };
        assert!(run_check(&missing_model).is_err());

        let _ = std::fs::remove_file(&trace);
    }

    #[test]
    fn fail_on_heal_and_validate_in_place_target_enforce_clean_requests() {
        assert!(validate_in_place_target("req.json").is_ok());
        assert!(validate_in_place_target(r"C:\tmp\req.json").is_ok());
        assert!(validate_in_place_target("trace.jsonl").is_err());
        assert!(validate_in_place_target("trace.jsonl:2").is_err());

        let report = CheckReport {
            rows: vec![
                CheckRow {
                    index: 1,
                    source: "turn1.json".into(),
                    branch: "main".into(),
                    model: "gpt-4o".into(),
                    kind: MatchKind::NewBranch,
                    heal_actions: vec!["sort tools".into()],
                    est_prompt_tokens: 500,
                    est_reused_tokens: 0,
                    parent_prefix_tokens: 0,
                    diagnosis: None,
                },
                CheckRow {
                    index: 2,
                    source: "turn2.json".into(),
                    branch: "main".into(),
                    model: "gpt-4o".into(),
                    kind: MatchKind::Continuation,
                    heal_actions: vec![],
                    est_prompt_tokens: 700,
                    est_reused_tokens: 500,
                    parent_prefix_tokens: 500,
                    diagnosis: None,
                },
            ],
        };
        assert_eq!(report.healed_requests(), 1);
        let opts = CheckOptions {
            fail_on_heal: true,
            summary_only: true,
            ..CheckOptions::default()
        };
        assert_eq!(report.exit_code(&opts), 1);
        let md = render_markdown(&report, &opts);
        assert!(md.contains("- Healed: 1"), "{md}");
        assert!(md.contains("--fail-on-heal"), "{md}");
        let doc: Value = serde_json::from_str(&render_json(&report, &opts)).unwrap();
        assert_eq!(doc["healed"], 1);
        assert_eq!(doc["passed"], false);

        let too_few_opts = CheckOptions {
            min_requests: Some(5),
            ..CheckOptions::default()
        };
        assert_eq!(report.exit_code(&too_few_opts), 1);
        assert!(render_markdown(&report, &too_few_opts).contains("--min-requests 5"));
        let too_few_json: Value =
            serde_json::from_str(&render_json(&report, &too_few_opts)).unwrap();
        assert_eq!(too_few_json["min_requests"], 5);
        assert_eq!(too_few_json["passed"], false);

        let diff_healed = DiffOutcome {
            verdict: "healed",
            busted: false,
            parent_source: "a.json".into(),
            current_source: "b.json".into(),
            api: ApiKind::OpenAiChat,
            model: "o3-mini".into(),
            heal_actions: vec!["sort tools".into()],
            est_prompt_tokens: 100,
            est_reused_tokens: 100,
            parent_tokens: 100,
            reuse_rate: 1.0,
            est_waste_5m_usd: None,
            est_waste_1h_usd: None,
            diagnosis: None,
        };
        assert!(diff_healed.requires_heal());
        assert!(!diff_healed.below_min_hit_rate(Some(0.95)));
        assert!(
            run_diff(&DiffOptions {
                min_hit_rate: Some(1.5),
                ..DiffOptions::default()
            })
            .is_err()
        );

        let clean_junit = render_diff_junit(&diff_healed);
        assert!(
            clean_junit.contains("<testsuite name=\"kvguard.diff\" tests=\"1\" failures=\"0\">")
        );
        assert!(
            clean_junit
                .contains("<testcase name=\"a.json -&gt; b.json\" classname=\"kvguard.diff\"/>")
        );

        let diff_busted = DiffOutcome {
            verdict: "busted",
            busted: true,
            est_waste_5m_usd: Some(0.0125),
            diagnosis: Some(crate::diff::Diagnosis {
                kind: crate::diff::MutationKind::SystemPromptChanged,
                json_path: "system".into(),
                old_value: "\"old\"".into(),
                new_value: "\"new\"".into(),
                divergence_byte: 10,
                divergence_token: 12,
                parent_tokens: 100,
                invalidated_tokens: 88,
                parent_excerpt: "old & system".into(),
                current_excerpt: "new <system>".into(),
                parent_window: vec!["old".into()],
                current_window: vec!["new".into()],
                exact_tokens: false,
            }),
            ..diff_healed
        };
        let bust_junit = render_diff_junit(&diff_busted);
        assert!(
            bust_junit.contains("<testsuite name=\"kvguard.diff\" tests=\"1\" failures=\"1\">")
        );
        assert!(bust_junit.contains("<failure type=\"system prompt changed\""));
        assert!(bust_junit.contains("est. waste $0.0125"));
        assert!(bust_junit.contains("old &amp; system"));
    }
}
