//! kvguard entrypoint: dispatches to wrapper, standalone TUI, attach or CI check mode.

use std::collections::HashMap;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;

use kvguard::cli::{
    Cli, Command, DiffFormat, PricesArgs, PricesFormat, PricesSort, ProxyArgs, StatusArgs,
};
use kvguard::monitor::{Monitor, TurnStatus, render_status_line};
use kvguard::pricing::{
    active_overrides, builtin_table, min_cacheable_tokens, price_for, saved_usd, wasted_usd,
    write_rate,
};
use kvguard::proxy::{self, AppState};
use kvguard::{ci, tui, wrapper};

/// Exit code for kvguard's own failures (distinct from a wrapped command's codes and CI's 1).
const EXIT_INTERNAL_ERROR: u8 = 2;
const HEADLESS_POLL: Duration = Duration::from_millis(300);

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("kvguard: {err:#}");
            ExitCode::from(EXIT_INTERNAL_ERROR)
        }
    }
}

async fn dispatch(cli: Cli) -> Result<ExitCode> {
    if let Some(prices) = &cli.proxy.prices {
        kvguard::pricing::load_overrides(prices)?;
    }
    match cli.command {
        Some(Command::Check(args)) => {
            let opts = args.to_options();
            if let Some(prices) = &args.prices {
                kvguard::pricing::load_overrides(prices)?;
            }
            let report = ci::run_check(&opts)?;
            let rendered = match args.effective_format() {
                ci::ReportFormat::Markdown => ci::render_markdown(&report, &opts),
                ci::ReportFormat::Json => ci::render_json(&report, &opts),
                ci::ReportFormat::Sarif => ci::render_sarif(&report, &opts),
                ci::ReportFormat::Junit => ci::render_junit(&report, &opts),
            };
            write_or_print(args.output.as_deref(), &rendered)?;
            Ok(ExitCode::from(report.exit_code(&opts)))
        }
        Some(Command::Attach(args)) => {
            tui::attach(args.url, args.token).await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Status(args)) => status(args).await,
        Some(Command::Prices(args)) => {
            print_prices(args)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Diff(args)) => {
            if let Some(prices) = &args.prices {
                kvguard::pricing::load_overrides(prices)?;
            }
            let outcome = ci::run_diff(&args.to_options())?;
            let rendered = match args.effective_format() {
                DiffFormat::Json => {
                    let mut out = ci::render_diff_json(&outcome);
                    out.push('\n');
                    out
                }
                DiffFormat::Markdown => ci::render_diff_markdown(&outcome),
                DiffFormat::Sarif => ci::render_diff_sarif(&outcome),
                DiffFormat::Junit => ci::render_diff_junit(&outcome),
                DiffFormat::Human => ci::render_diff_human(&outcome),
            };
            write_or_print(args.output.as_deref(), &rendered)?;
            if (args.fail_on_bust && outcome.busted)
                || (args.fail_on_heal && outcome.requires_heal())
                || outcome.exceeds_waste_budget(args.max_waste_usd)
                || outcome.below_min_hit_rate(args.min_hit_rate)
            {
                Ok(ExitCode::from(1))
            } else {
                Ok(ExitCode::SUCCESS)
            }
        }
        Some(Command::Heal(args)) => {
            if args.in_place {
                let target = ci::validate_in_place_target(&args.input)?.to_path_buf();
                let outcome = ci::run_heal(&args.to_options())?;
                if outcome.changed {
                    let rendered = ci::render_heal_output(&outcome, false);
                    write_or_print(Some(&target), &rendered)?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            let outcome = ci::run_heal(&args.to_options())?;
            let rendered = ci::render_heal_output(&outcome, args.json);
            write_or_print(args.output.as_deref(), &rendered)?;
            if args.check && outcome.changed {
                Ok(ExitCode::from(1))
            } else {
                Ok(ExitCode::SUCCESS)
            }
        }
        None if !cli.wrapped.is_empty() => wrapper::run(&cli.proxy, &cli.wrapped).await,
        None => standalone(&cli.proxy).await.map(|()| ExitCode::SUCCESS),
    }
}

/// `kvguard status`: totals of a running proxy, as a summary, JSON snapshot, or a single status line.
async fn status(args: StatusArgs) -> Result<ExitCode> {
    let (url, token) = tui::resolve_target(args.url, args.token);
    match tui::DataSource::remote(&url, token).fetch().await {
        Ok(snapshot) if args.json => println!("{}", serde_json::to_string_pretty(&snapshot)?),
        Ok(snapshot) if args.line => println!("{}", render_status_line(&snapshot)),
        Ok(snapshot) => print!("{}", wrapper::render_summary(&snapshot)),
        // A status line must never break the prompt it is embedded in.
        Err(_) if args.line => println!("kvguard off"),
        Err(err) => anyhow::bail!("no kvguard proxy at {url}: {err:#}"),
    }
    Ok(ExitCode::SUCCESS)
}

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn validate_non_neg_usd(flag: &str, value: f64) -> Result<f64> {
    if !value.is_finite() || value < 0.0 {
        anyhow::bail!("{flag} must be a finite non-negative USD amount, got {value}");
    }
    Ok(value)
}

fn filter_usd_band(
    entries: &mut Vec<(&str, kvguard::pricing::Price, bool)>,
    min_flag: &str,
    min_val: Option<f64>,
    max_flag: &str,
    max_val: Option<f64>,
    extract: fn(&kvguard::pricing::Price) -> f64,
) -> Result<()> {
    let min_bound = min_val
        .map(|v| validate_non_neg_usd(min_flag, v))
        .transpose()?;
    let max_bound = max_val
        .map(|v| validate_non_neg_usd(max_flag, v))
        .transpose()?;
    if let (Some(lo), Some(hi)) = (min_bound, max_bound)
        && lo > hi
    {
        anyhow::bail!("{min_flag} ({lo}) cannot exceed {max_flag} ({hi})");
    }
    if let Some(lo) = min_bound {
        entries.retain(|(_, price, _)| extract(price) >= lo);
    }
    if let Some(hi) = max_bound {
        entries.retain(|(_, price, _)| extract(price) <= hi);
    }
    Ok(())
}

fn print_prices(args: PricesArgs) -> Result<()> {
    use std::fmt::Write as _;

    let fmt = args.effective_format();

    if let Some(validate_path) = args.validate.as_deref() {
        if fmt == PricesFormat::Csv {
            anyhow::bail!("--format csv is only supported for price table listings");
        }
        let entries = kvguard::pricing::parse_overrides_file(validate_path)?;
        let rendered = if fmt == PricesFormat::Json {
            let doc = serde_json::json!({
                "valid": true,
                "path": validate_path.display().to_string(),
                "entries": entries.len(),
                "models": entries.iter().map(|(pattern, price)| serde_json::json!({
                    "pattern": pattern,
                    "input": price.input,
                    "cache_write": price.cache_write,
                    "cache_read": price.cache_read,
                })).collect::<Vec<_>>(),
            });
            format!("{}\n", serde_json::to_string_pretty(&doc)?)
        } else {
            format!(
                "Valid prices file: {} ({} pattern(s))\n",
                validate_path.display(),
                entries.len()
            )
        };
        return write_or_print(args.output.as_deref(), &rendered);
    }

    if let Some(prices) = &args.prices {
        kvguard::pricing::load_overrides(prices)?;
    }

    if let Some(model) = args.model.as_deref() {
        if fmt == PricesFormat::Csv {
            anyhow::bail!("--format csv is only supported for price table listings");
        }
        let price = price_for(model)
            .ok_or_else(|| anyhow::anyhow!("unknown model pricing for {model:?}"))?;
        let min_tok = min_cacheable_tokens(model);
        let write_1h = write_rate(price, true);
        let save = saved_usd(price, args.tokens);
        let waste_5m = wasted_usd(price, args.tokens, false);
        let waste_1h = wasted_usd(price, args.tokens, true);
        let rendered = if fmt == PricesFormat::Json {
            let doc = serde_json::json!({
                "model": model,
                "tokens": args.tokens,
                "min_cacheable_tokens": min_tok,
                "price": price,
                "write_1h": write_1h,
                "est_saved_usd": save,
                "est_waste_5m_usd": waste_5m,
                "est_waste_1h_usd": waste_1h,
            });
            format!("{}\n", serde_json::to_string_pretty(&doc)?)
        } else {
            let mut out = String::new();
            let _ = writeln!(out, "Model            : {model}");
            let _ = writeln!(out, "Input ($/1M)     : ${:.4}", price.input);
            let _ = writeln!(out, "Write 5m ($/1M)  : ${:.4}", price.cache_write);
            let _ = writeln!(out, "Write 1h ($/1M)  : ${:.4}", write_1h);
            let _ = writeln!(out, "Cache Read ($/1M): ${:.4}", price.cache_read);
            let _ = writeln!(out, "Min Cacheable    : {min_tok} tokens");
            let _ = writeln!(
                out,
                "Estimate @ {} tok: saved ${save:.4} | 5m bust waste ${waste_5m:.4} | 1h bust waste ${waste_1h:.4}",
                args.tokens
            );
            out
        };
        return write_or_print(args.output.as_deref(), &rendered);
    }

    let filter = args
        .filter
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let mut entries: Vec<(&str, kvguard::pricing::Price, bool)> = Vec::new();
    if !args.builtin_only
        && let Some(overrides) = active_overrides()
    {
        for (pattern, price) in overrides {
            if filter
                .as_deref()
                .is_none_or(|f| pattern.to_ascii_lowercase().contains(f))
            {
                entries.push((pattern.as_str(), *price, true));
            }
        }
    }
    if !args.overrides_only {
        for (pattern, price) in builtin_table() {
            if filter
                .as_deref()
                .is_none_or(|f| pattern.to_ascii_lowercase().contains(f))
            {
                entries.push((pattern, *price, false));
            }
        }
    }

    if let Some(ex) = args
        .exclude
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        entries.retain(|(pattern, _, _)| !pattern.to_ascii_lowercase().contains(&ex));
    }

    filter_usd_band(
        &mut entries,
        "--min-savings",
        args.min_savings,
        "--max-savings",
        args.max_savings,
        |p| p.input - p.cache_read,
    )?;

    if let Some(min_pct) = args.min_savings_pct
        && (!min_pct.is_finite() || !(0.0..=100.0).contains(&min_pct))
    {
        anyhow::bail!("--min-savings-pct must be a finite percentage in 0..=100, got {min_pct}");
    }
    if let Some(max_pct) = args.max_savings_pct
        && (!max_pct.is_finite() || !(0.0..=100.0).contains(&max_pct))
    {
        anyhow::bail!("--max-savings-pct must be a finite percentage in 0..=100, got {max_pct}");
    }
    if let (Some(lo), Some(hi)) = (args.min_savings_pct, args.max_savings_pct)
        && lo > hi
    {
        anyhow::bail!("--min-savings-pct ({lo}) cannot exceed --max-savings-pct ({hi})");
    }
    if let Some(min_pct) = args.min_savings_pct {
        entries.retain(|(_, p, _)| {
            p.input > 0.0 && ((p.input - p.cache_read) / p.input * 100.0 + 1e-9) >= min_pct
        });
    }
    if let Some(max_pct) = args.max_savings_pct {
        entries.retain(|(_, p, _)| {
            p.input > 0.0 && ((p.input - p.cache_read) / p.input * 100.0 - 1e-9) <= max_pct
        });
    }
    if let Some(min_be) = args.min_breakeven_reads
        && (!min_be.is_finite() || min_be < 0.0)
    {
        anyhow::bail!("--min-breakeven-reads must be a finite non-negative number, got {min_be}");
    }
    if let Some(max_be) = args.max_breakeven_reads
        && (!max_be.is_finite() || max_be < 0.0)
    {
        anyhow::bail!("--max-breakeven-reads must be a finite non-negative number, got {max_be}");
    }
    if let (Some(lo), Some(hi)) = (args.min_breakeven_reads, args.max_breakeven_reads)
        && lo > hi
    {
        anyhow::bail!("--min-breakeven-reads ({lo}) cannot exceed --max-breakeven-reads ({hi})");
    }
    if let Some(min_be) = args.min_breakeven_reads {
        entries.retain(|(_, p, _)| (breakeven_reads(*p) + 1e-9) >= min_be);
    }
    if let Some(max_be) = args.max_breakeven_reads {
        entries.retain(|(_, p, _)| {
            let be = breakeven_reads(*p);
            be.is_finite() && (be - 1e-9) <= max_be
        });
    }

    if args.no_write_surcharge {
        entries.retain(|(_, p, _)| p.cache_write <= p.input + 1e-12);
    }
    if args.only_write_surcharge {
        entries.retain(|(_, p, _)| p.cache_write > p.input + 1e-12);
    }

    filter_usd_band(
        &mut entries,
        "--min-input",
        args.min_input,
        "--max-input",
        args.max_input,
        |p| p.input,
    )?;
    filter_usd_band(
        &mut entries,
        "--min-read",
        args.min_read,
        "--max-read",
        args.max_read,
        |p| p.cache_read,
    )?;

    filter_usd_band(
        &mut entries,
        "--min-write",
        args.min_write,
        "--max-write",
        args.max_write,
        |p| p.cache_write,
    )?;

    if let (Some(lo), Some(hi)) = (args.min_cacheable, args.max_cacheable)
        && lo > hi
    {
        anyhow::bail!("--min-cacheable ({lo}) cannot exceed --max-cacheable ({hi})");
    }
    if let Some(lo) = args.min_cacheable {
        entries.retain(|(pattern, _, _)| min_cacheable_tokens(pattern) >= lo);
    }
    if let Some(hi) = args.max_cacheable {
        entries.retain(|(pattern, _, _)| min_cacheable_tokens(pattern) <= hi);
    }

    match args.sort {
        PricesSort::Table => {}
        PricesSort::Pattern => entries.sort_by(|a, b| {
            a.0.to_ascii_lowercase()
                .cmp(&b.0.to_ascii_lowercase())
                .then_with(|| a.0.cmp(b.0))
        }),
        PricesSort::Input | PricesSort::Write | PricesSort::Read => {
            entries.sort_by(|a, b| {
                let (ka, kb) = match args.sort {
                    PricesSort::Input => (a.1.input, b.1.input),
                    PricesSort::Write => (a.1.cache_write, b.1.cache_write),
                    PricesSort::Read => (a.1.cache_read, b.1.cache_read),
                    _ => unreachable!(),
                };
                ka.partial_cmp(&kb)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(b.0))
            });
        }
        PricesSort::Savings => entries.sort_by(|a, b| {
            let sav_a = a.1.input - a.1.cache_read;
            let sav_b = b.1.input - b.1.cache_read;
            sav_b
                .partial_cmp(&sav_a)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(b.0))
        }),
        PricesSort::SavingsPct => entries.sort_by(|a, b| {
            let pct_of = |p: kvguard::pricing::Price| {
                if p.input > 0.0 {
                    (p.input - p.cache_read) / p.input * 100.0
                } else {
                    0.0
                }
            };
            pct_of(b.1)
                .partial_cmp(&pct_of(a.1))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(b.0))
        }),
        PricesSort::Breakeven => entries.sort_by(|a, b| {
            breakeven_reads(a.1)
                .partial_cmp(&breakeven_reads(b.1))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(b.0))
        }),
    }

    if args.reverse {
        entries.reverse();
    }

    if let Some(limit) = args.limit {
        if limit == 0 {
            anyhow::bail!("--limit must be at least 1, got 0");
        }
        entries.truncate(limit);
    }

    let no_matches = entries.is_empty();
    let rendered = match fmt {
        PricesFormat::Json => {
            let rows: Vec<serde_json::Value> = entries
                .iter()
                .map(|(pattern, price, is_override)| {
                    serde_json::json!({
                        "pattern": pattern,
                        "override": is_override,
                        "input": price.input,
                        "cache_write": price.cache_write,
                        "write_1h": write_rate(*price, true),
                        "cache_read": price.cache_read,
                        "min_cacheable_tokens": min_cacheable_tokens(pattern),
                    })
                })
                .collect();
            format!(
                "{}\n",
                serde_json::to_string_pretty(&serde_json::json!({ "models": rows }))?
            )
        }
        PricesFormat::Csv => {
            let mut out = String::from(
                "pattern,source,input_usd_per_1m,write_5m_usd_per_1m,write_1h_usd_per_1m,cache_read_usd_per_1m,min_cacheable_tokens\n",
            );
            for (pattern, price, is_override) in entries {
                let src = if is_override { "override" } else { "builtin" };
                let _ = writeln!(
                    out,
                    "{},{},{:.4},{:.4},{:.4},{:.4},{}",
                    csv_field(pattern),
                    src,
                    price.input,
                    price.cache_write,
                    write_rate(price, true),
                    price.cache_read,
                    min_cacheable_tokens(pattern),
                );
            }
            out
        }
        PricesFormat::Markdown => {
            let mut out = String::from(
                "| pattern | source | input ($/1M) | write 5m ($/1M) | write 1h ($/1M) | read ($/1M) | min tokens |\n\
                 |---|---|---:|---:|---:|---:|---:|\n",
            );
            for (pattern, price, is_override) in entries {
                let src = if is_override { "override" } else { "builtin" };
                let _ = writeln!(
                    out,
                    "| `{pattern}` | {src} | {:.4} | {:.4} | {:.4} | {:.4} | {} |",
                    price.input,
                    price.cache_write,
                    write_rate(price, true),
                    price.cache_read,
                    min_cacheable_tokens(pattern),
                );
            }
            out
        }
    };
    write_or_print(args.output.as_deref(), &rendered)?;
    if args.require_match && no_matches {
        anyhow::bail!("no models matched the active --prices filters");
    }
    Ok(())
}

/// Proxy + full-screen TUI (or line output with `--no-tui`) until the user quits.
async fn standalone(args: &ProxyArgs) -> Result<()> {
    let config = args.to_config(|key| std::env::var(key).ok());
    let monitor = Arc::new(Monitor::new(
        config.heal_on_start,
        config.prefill_tok_per_sec,
    ));
    monitor.set_partial_threshold(config.partial_threshold);
    let state = AppState::new(config, Arc::clone(&monitor))?;
    let token = state.control_token().to_string();
    let listener = proxy::bind(args.port).await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(proxy::serve(listener, state));
    // `kvguard status` / `attach` read the control token from here.
    wrapper::write_attach_file(&url, &token)?;

    let result = if args.no_tui {
        eprintln!("kvguard: control token (x-kvguard-token / Bearer): {token}");
        headless(&monitor, &url).await
    } else {
        tui::run(tui::DataSource::Local(Arc::clone(&monitor))).await
    };
    server.abort();
    wrapper::remove_attach_file();
    eprint!("{}", wrapper::render_summary(&monitor.snapshot()));
    result
}

fn breakeven_reads(p: kvguard::pricing::Price) -> f64 {
    if p.cache_write <= p.input {
        0.0
    } else if p.input > p.cache_read {
        (p.cache_write - p.input) / (p.input - p.cache_read)
    } else {
        f64::INFINITY
    }
}

fn write_or_print(output: Option<&std::path::Path>, rendered: &str) -> Result<()> {
    if let Some(out_path) = output {
        if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(out_path, rendered)?;
    } else {
        print!("{rendered}");
    }
    Ok(())
}

/// Print a line per analyzed turn until Ctrl-C, and again whenever its status changes:
/// provider usage arrives after the stream ends and can turn a HIT into PARTIAL or MISS.
async fn headless(monitor: &Monitor, url: &str) -> Result<()> {
    eprintln!("kvguard: listening on {url}");
    eprintln!("  ANTHROPIC_BASE_URL={url}  OPENAI_BASE_URL={url}/v1  OLLAMA_HOST={url}");
    let mut printed: HashMap<u64, TurnStatus> = HashMap::new();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            () = tokio::time::sleep(HEADLESS_POLL) => {}
        }
        for turn in monitor.snapshot().turns {
            let analyzed = turn.est_prompt_tokens.is_some() || turn.status == TurnStatus::Error;
            if !analyzed || printed.insert(turn.id, turn.status) == Some(turn.status) {
                continue;
            }
            let hit = turn
                .hit_ratio()
                .map_or_else(|| "  –".to_string(), |r| format!("{:>3.0}%", r * 100.0));
            let slot = turn
                .slot
                .map(|s| format!(" [slot {s}]"))
                .unwrap_or_default();
            let (cause, _) = tui::ui::cause(&turn);
            println!(
                "#{:02} {}{slot} {} {hit} {cause}",
                turn.id, turn.branch, turn.model
            );
        }
    }
}
