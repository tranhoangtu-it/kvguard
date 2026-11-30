//! USD cost of cache hits/misses and local GPU prefill time.
//!
//! Prices are list prices in USD per million input tokens and are estimates: provider
//! pricing changes, and unknown model versions fall back to their family's price.

use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result};

/// User-supplied prices from `--prices`, matched before the built-in table.
static OVERRIDES: OnceLock<Vec<(String, Price)>> = OnceLock::new();

/// Parse and validate a `--prices` JSON override file without mutating global overrides.
///
/// Rejects empty patterns, non-finite/negative rates, and `cache_read > cache_write`.
pub fn parse_overrides_file(path: &Path) -> Result<Vec<(String, Price)>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read prices file {}", path.display()))?;
    let parsed: std::collections::BTreeMap<String, Price> = serde_json::from_str(&raw)
        .with_context(|| format!("invalid prices file {}", path.display()))?;
    let mut entries: Vec<(String, Price)> = Vec::with_capacity(parsed.len());
    for (pattern, price) in parsed {
        let norm = pattern.trim().to_ascii_lowercase();
        if norm.is_empty() {
            anyhow::bail!("prices override contains an empty model pattern");
        }
        for (field, val) in [
            ("input", price.input),
            ("cache_write", price.cache_write),
            ("cache_read", price.cache_read),
        ] {
            if !val.is_finite() || val < 0.0 {
                anyhow::bail!("prices override {norm:?} has invalid {field} rate: {val}");
            }
        }
        if price.cache_read > price.cache_write {
            anyhow::bail!(
                "prices override {norm:?} has cache_read ({}) > cache_write ({})",
                price.cache_read,
                price.cache_write
            );
        }
        entries.push((norm, price));
    }
    // Longest pattern first, so "claude-opus-4-1" wins over "opus".
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.0.len()));
    Ok(entries)
}

/// Load `{"model-substring": {"input": …, "cache_write": …, "cache_read": …}}` (USD per
/// million tokens). Returns the number of entries. Only the first call takes effect.
pub fn load_overrides(path: &Path) -> Result<usize> {
    let entries = parse_overrides_file(path)?;
    let count = entries.len();
    let _ = OVERRIDES.set(entries);
    Ok(count)
}

/// Per-million-token input prices.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Price {
    pub input: f64,
    /// Price of writing a token into the cache (Anthropic charges a premium; OpenAI does not).
    pub cache_write: f64,
    pub cache_read: f64,
}

const fn anthropic(input: f64) -> Price {
    Price {
        input,
        cache_write: input * 1.25,
        cache_read: input * 0.1,
    }
}

const fn openai(input: f64, cache_read: f64) -> Price {
    Price {
        input,
        cache_write: input,
        cache_read,
    }
}

/// Ordered (most specific first) substring table.
const PRICE_TABLE: &[(&str, Price)] = &[
    ("opus-4-1", anthropic(15.0)),
    ("opus-4-0", anthropic(15.0)),
    ("opus-4-2025", anthropic(15.0)),
    ("claude-3-opus", anthropic(15.0)),
    ("opus", anthropic(5.0)),
    ("sonnet", anthropic(3.0)),
    ("haiku-3-5", anthropic(0.8)),
    ("3-5-haiku", anthropic(0.8)),
    ("claude-3-haiku", anthropic(0.25)),
    ("haiku", anthropic(1.0)),
    ("gpt-5-nano", openai(0.05, 0.005)),
    ("gpt-5-mini", openai(0.25, 0.025)),
    ("gpt-5", openai(1.25, 0.125)),
    ("gpt-4.1-nano", openai(0.1, 0.025)),
    ("gpt-4.1-mini", openai(0.4, 0.1)),
    ("gpt-4.1", openai(2.0, 0.5)),
    ("gpt-4o-mini", openai(0.15, 0.075)),
    ("gpt-4o", openai(2.5, 1.25)),
    ("o4-mini", openai(1.1, 0.275)),
    ("o3-mini", openai(1.1, 0.55)),
    ("o3", openai(2.0, 0.5)),
    ("o1-mini", openai(1.1, 0.55)),
    ("o1", openai(15.0, 7.5)),
    ("gemini-2.5-pro", openai(1.25, 0.3125)),
    ("gemini-2.5-flash-lite", openai(0.10, 0.025)),
    ("gemini-2.5-flash", openai(0.3, 0.075)),
    ("gemini-2.0-flash", openai(0.10, 0.025)),
    ("deepseek-reasoner", openai(0.55, 0.14)),
    ("deepseek-r1", openai(0.55, 0.14)),
    ("deepseek-chat", openai(0.27, 0.07)),
    ("deepseek-v3", openai(0.27, 0.07)),
    ("grok-4-fast", openai(0.20, 0.05)),
    ("grok-4", openai(3.00, 0.75)),
    ("grok-3-mini", openai(0.30, 0.075)),
    ("grok-3", openai(3.0, 0.75)),
    ("qwen-max", openai(1.60, 0.32)),
    ("qwen-plus", openai(0.40, 0.08)),
    ("qwen-turbo", openai(0.05, 0.01)),
    ("mistral-large", openai(2.00, 0.20)),
    ("codestral", openai(0.30, 0.03)),
    ("devstral", openai(0.10, 0.025)),
    ("magistral", openai(2.00, 0.50)),
    ("command-r-plus", openai(2.50, 0.25)),
    ("command-a", openai(2.50, 0.25)),
    ("command-r", openai(0.15, 0.015)),
    ("llama-4-maverick", openai(0.27, 0.07)),
    ("llama-4-scout", openai(0.11, 0.03)),
    ("llama-3.3-70b", openai(0.23, 0.06)),
    ("nova-premier", openai(2.50, 0.625)),
    ("nova-pro", openai(0.80, 0.20)),
    ("nova-lite", openai(0.06, 0.015)),
    ("nova-micro", openai(0.035, 0.00875)),
    ("kimi-k2", openai(0.60, 0.15)),
    ("qwen3-coder-plus", openai(1.00, 0.20)),
    ("sonar-reasoning-pro", openai(2.00, 0.50)),
    ("sonar-pro", openai(3.00, 0.75)),
    ("glm-4.5-air", openai(0.20, 0.04)),
    ("glm-4.5", openai(0.60, 0.11)),
    ("minimax-m1", openai(0.40, 0.04)),
    ("pixtral-large", openai(2.00, 0.20)),
    ("nemotron-ultra", openai(0.60, 0.15)),
    ("nemotron-super", openai(0.30, 0.075)),
    ("jamba-1.6-large", openai(2.00, 0.50)),
    ("jamba-1.6-mini", openai(0.20, 0.05)),
    ("bamba-9b", openai(0.10, 0.025)),
    ("arctic-instruct", openai(0.24, 0.06)),
    ("yi-lightning", openai(0.14, 0.035)),
    ("yi-large", openai(3.00, 0.75)),
    ("granite-3-8b", openai(0.20, 0.05)),
    ("granite-3-2b", openai(0.10, 0.025)),
    ("solar-pro", openai(0.15, 0.0375)),
    ("reka-core", openai(3.00, 0.75)),
    ("olmo-2-32b", openai(0.20, 0.05)),
    ("aya-expanse-32b", openai(0.50, 0.125)),
    ("hermes-3-70b", openai(0.40, 0.10)),
    ("phi-4", openai(0.07, 0.0175)),
    ("step-2-16k", openai(1.50, 0.30)),
    ("doubao-1.5-pro", openai(0.11, 0.028)),
    ("hunyuan-turbos", openai(0.11, 0.028)),
    ("ernie-4.5", openai(0.55, 0.14)),
    ("internlm3-8b", openai(0.10, 0.025)),
    ("baichuan4-turbo", openai(2.00, 0.50)),
    ("spark-4.0-ultra", openai(1.80, 0.45)),
    ("telechat-2", openai(0.35, 0.0875)),
    ("seed-1.6", openai(0.40, 0.10)),
    ("skywork-o1", openai(1.20, 0.30)),
    ("exaone-3.5", openai(0.20, 0.05)),
    ("hyperclova-x", openai(1.50, 0.375)),
    ("mercury-coder", openai(0.25, 0.0625)),
    ("palmyra-x5", openai(0.60, 0.15)),
    ("dbrx-instruct", openai(0.75, 0.1875)),
    ("falcon-3", openai(0.15, 0.0375)),
    ("lfm-7b", openai(0.10, 0.025)),
    ("c4ai-plus", openai(0.80, 0.20)),
    ("stablelm-2", openai(0.12, 0.03)),
    ("athene-v2", openai(0.35, 0.0875)),
    ("breeze-2", openai(0.09, 0.0225)),
    ("sea-lion-v3", openai(0.18, 0.045)),
    ("teuken-7b", openai(0.14, 0.035)),
    ("eurollm-9b", openai(0.16, 0.04)),
    ("jais-70b", openai(0.50, 0.125)),
    ("saba-24b", openai(0.79, 0.1975)),
    ("sarvam-m", openai(0.22, 0.055)),
    ("viking-33b", openai(0.30, 0.075)),
    ("gemma-3-27b", openai(0.20, 0.05)),
    ("qwq-32b", openai(0.40, 0.10)),
    ("cogito-70b", openai(0.90, 0.225)),
    ("marin-8b", openai(0.15, 0.0375)),
    ("smollm2-1.7b", openai(0.05, 0.0125)),
    ("pleias-3b", openai(0.08, 0.02)),
    ("apertus-70b", openai(0.65, 0.1625)),
    ("latam-gpt", openai(0.35, 0.0875)),
    ("kanana-1.5", openai(0.18, 0.045)),
    ("sarashina-2.2", openai(0.24, 0.06)),
    ("plamo-2", openai(0.30, 0.075)),
    ("rakuten-ai-2.0", openai(0.28, 0.07)),
    ("swallow-70b", openai(0.55, 0.1375)),
    ("tsuzumi-7b", openai(0.14, 0.035)),
    ("bielik-11b", openai(0.16, 0.04)),
    ("aya-vision-32b", openai(0.45, 0.1125)),
    ("seal-32b", openai(0.32, 0.08)),
    ("tigerbot-70b", openai(0.50, 0.125)),
    ("aquila2-34b", openai(0.30, 0.075)),
    ("bluelm-7b", openai(0.12, 0.03)),
    ("minicpm-4", openai(0.10, 0.025)),
    ("yuan-2.0", openai(0.22, 0.055)),
    ("mengzi-3", openai(0.16, 0.04)),
    ("orion-14b", openai(0.18, 0.045)),
    ("molmo-72b", openai(0.90, 0.225)),
    ("ovis2-34b", openai(0.35, 0.0875)),
    ("zamba2-7b", openai(0.12, 0.03)),
    ("hymba-1.5b", openai(0.06, 0.015)),
    ("granite-4-tiny", openai(0.08, 0.02)),
    ("glm-4.6", openai(0.60, 0.15)),
    ("minimax-m2", openai(0.30, 0.075)),
    ("pixtral-12b", openai(0.15, 0.0375)),
    ("granite-vision", openai(0.18, 0.045)),
    ("voxtral-small", openai(0.10, 0.025)),
    ("liquid-lfm2", openai(0.08, 0.02)),
    ("ernie-x1", openai(0.28, 0.07)),
];

/// Look up a price by model id (case-insensitive substring match).
pub fn price_for(model: &str) -> Option<Price> {
    let model = model.to_ascii_lowercase();
    let overridden = OVERRIDES.get().and_then(|entries| {
        entries
            .iter()
            .find(|(pattern, _)| model.contains(pattern.as_str()))
            .map(|(_, price)| *price)
    });
    if overridden.is_some() {
        return overridden;
    }
    PRICE_TABLE
        .iter()
        .find(|(pattern, _)| model.contains(pattern))
        .map(|(_, price)| *price)
}

/// Built-in model substring pricing table (most specific pattern first).
pub fn builtin_table() -> &'static [(&'static str, Price)] {
    PRICE_TABLE
}

/// Active `--prices` overrides if loaded.
pub fn active_overrides() -> Option<&'static [(String, Price)]> {
    OVERRIDES.get().map(Vec::as_slice)
}

/// Anthropic bills 1-hour cache writes at 2× input instead of 1.25× for the 5-minute TTL.
const ONE_HOUR_WRITE_MULTIPLIER: f64 = 2.0;

/// Price of writing one million tokens to the cache.
pub fn write_rate(price: Price, one_hour_ttl: bool) -> f64 {
    if one_hour_ttl {
        price.input * ONE_HOUR_WRITE_MULTIPLIER
    } else {
        price.cache_write
    }
}

/// Money lost because `invalidated_tokens` had to be (re)written instead of read from cache.
pub fn wasted_usd(price: Price, invalidated_tokens: u64, one_hour_ttl: bool) -> f64 {
    per_million(invalidated_tokens) * (write_rate(price, one_hour_ttl) - price.cache_read)
}

/// Smallest prompt (in tokens) a provider will cache, used to avoid false MISS/PARTIAL alerts.
///
/// Values are deliberately conservative: a higher threshold only suppresses alerts on
/// short prompts, it never invents one.
pub fn min_cacheable_tokens(model: &str) -> u64 {
    let model = model.to_ascii_lowercase();
    if model.contains("opus") {
        4_096
    } else if model.contains("haiku")
        || model.contains("sonnet-4-6")
        || model.contains("sonnet-5")
        || model.contains("gemini-2.5-pro")
    {
        2_048
    } else {
        1_024
    }
}

/// Money saved because `cached_tokens` were read from cache instead of billed at full price.
pub fn saved_usd(price: Price, cached_tokens: u64) -> f64 {
    per_million(cached_tokens) * (price.input - price.cache_read)
}

/// Seconds of prefill for `tokens` at `tokens_per_sec`.
pub fn prefill_seconds(tokens: u64, tokens_per_sec: f64) -> f64 {
    if tokens_per_sec <= 0.0 {
        0.0
    } else {
        tokens as f64 / tokens_per_sec
    }
}

fn per_million(tokens: u64) -> f64 {
    tokens as f64 / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specific_patterns_win_over_family() {
        assert_eq!(price_for("claude-opus-4-1-20250805").unwrap().input, 15.0);
        assert_eq!(price_for("claude-opus-4-5-20251101").unwrap().input, 5.0);
        assert_eq!(price_for("gpt-5-mini").unwrap().input, 0.25);
        assert_eq!(price_for("gemini-2.5-flash-lite").unwrap().input, 0.10);
        assert_eq!(price_for("gemini-2.0-flash").unwrap().input, 0.10);
        assert_eq!(price_for("deepseek-chat").unwrap().input, 0.27);
        assert_eq!(price_for("deepseek-reasoner").unwrap().cache_read, 0.14);
        assert_eq!(price_for("grok-3-mini").unwrap().input, 0.30);
        assert_eq!(price_for("grok-3-mini").unwrap().cache_read, 0.075);
        assert_eq!(price_for("grok-3").unwrap().input, 3.0);
        assert_eq!(price_for("grok-3").unwrap().cache_read, 0.75);
        assert_eq!(price_for("o3-mini").unwrap().input, 1.1);
        assert_eq!(price_for("o3-mini").unwrap().cache_read, 0.55);
        assert_eq!(price_for("o1").unwrap().input, 15.0);
        assert_eq!(price_for("o1").unwrap().cache_read, 7.5);
        assert_eq!(price_for("qwen-max").unwrap().input, 1.60);
        assert_eq!(price_for("qwen-max").unwrap().cache_read, 0.32);
        assert_eq!(price_for("qwen-plus").unwrap().input, 0.40);
        assert_eq!(price_for("qwen-turbo").unwrap().cache_read, 0.01);
        assert_eq!(price_for("mistral-large").unwrap().input, 2.00);
        assert_eq!(price_for("codestral").unwrap().cache_read, 0.03);
        assert_eq!(price_for("command-a").unwrap().input, 2.50);
        assert_eq!(price_for("command-r-plus").unwrap().cache_read, 0.25);
        assert_eq!(price_for("command-r-08-2024").unwrap().input, 0.15);
        assert_eq!(price_for("llama-4-maverick").unwrap().cache_read, 0.07);
        assert_eq!(price_for("llama-4-scout").unwrap().input, 0.11);
        assert_eq!(price_for("meta-llama-3.3-70b").unwrap().cache_read, 0.06);
        assert_eq!(price_for("amazon.nova-pro-v1:0").unwrap().input, 0.80);
        assert_eq!(
            price_for("amazon.nova-lite-v1:0").unwrap().cache_read,
            0.015
        );
        assert_eq!(price_for("nova-micro").unwrap().input, 0.035);
        assert_eq!(price_for("bamba-9b-v2").unwrap().input, 0.10);
        assert_eq!(
            price_for("snowflake-arctic-instruct").unwrap().cache_read,
            0.06
        );
        assert_eq!(price_for("yi-lightning").unwrap().input, 0.14);
        assert_eq!(price_for("yi-large").unwrap().cache_read, 0.75);
        assert_eq!(price_for("ibm-granite-3-8b-instruct").unwrap().input, 0.20);
        assert_eq!(price_for("granite-3-2b").unwrap().cache_read, 0.025);
        assert_eq!(price_for("solar-pro-preview").unwrap().input, 0.15);
        assert_eq!(price_for("reka-core-2025").unwrap().cache_read, 0.75);
        assert_eq!(price_for("hermes-3-70b").unwrap().input, 0.40);
        assert_eq!(price_for("microsoft-phi-4").unwrap().cache_read, 0.0175);
        assert_eq!(price_for("olmo-2-32b-instruct").unwrap().input, 0.20);
        assert_eq!(price_for("aya-expanse-32b").unwrap().cache_read, 0.125);
        assert_eq!(price_for("molmo-72b").unwrap().input, 0.90);
        assert_eq!(price_for("ovis2-34b").unwrap().cache_read, 0.0875);
        assert_eq!(price_for("zamba2-7b").unwrap().input, 0.12);
        assert_eq!(price_for("hymba-1.5b").unwrap().cache_read, 0.015);
        assert_eq!(price_for("granite-4-tiny").unwrap().input, 0.08);
        assert_eq!(price_for("glm-4.6").unwrap().cache_read, 0.15);
        assert_eq!(price_for("minimax-m2").unwrap().input, 0.30);
        assert_eq!(price_for("pixtral-12b").unwrap().cache_read, 0.0375);
        assert_eq!(price_for("granite-vision").unwrap().input, 0.18);
        assert_eq!(price_for("voxtral-small").unwrap().cache_read, 0.025);
        assert_eq!(price_for("liquid-lfm2").unwrap().input, 0.08);
        assert_eq!(price_for("ernie-x1").unwrap().cache_read, 0.07);
        assert!(price_for("qwen3-coder-30b").is_none());
    }

    #[test]
    fn wasted_uses_write_minus_read() {
        let p = price_for("claude-sonnet-4-5").unwrap();
        let wasted = wasted_usd(p, 1_000_000, false);
        assert!((wasted - (3.75 - 0.3)).abs() < 1e-9);
        let wasted_1h = wasted_usd(p, 1_000_000, true);
        assert!((wasted_1h - (6.0 - 0.3)).abs() < 1e-9);
    }

    #[test]
    fn minimum_cacheable_sizes_are_conservative() {
        assert_eq!(min_cacheable_tokens("claude-opus-4-6"), 4_096);
        assert_eq!(min_cacheable_tokens("claude-haiku-4-5"), 2_048);
        assert_eq!(min_cacheable_tokens("gemini-2.5-pro"), 2_048);
        assert_eq!(min_cacheable_tokens("gemini-2.5-flash"), 1_024);
        assert_eq!(min_cacheable_tokens("claude-sonnet-4-5"), 1_024);
        assert_eq!(min_cacheable_tokens("gpt-5"), 1_024);
    }

    #[test]
    fn parse_overrides_file_validates_rates_and_sorting() {
        let ok_path =
            std::env::temp_dir().join(format!("kvguard-prices-ok-{}.json", std::process::id()));
        std::fs::write(
            &ok_path,
            r#"{"opus":{"input":5,"cache_write":6.25,"cache_read":0.5},"claude-opus-4-1":{"input":15,"cache_write":18.75,"cache_read":1.5}}"#,
        )
        .unwrap();
        let entries = parse_overrides_file(&ok_path).expect("valid overrides");
        assert_eq!(entries[0].0, "claude-opus-4-1");
        assert_eq!(entries[1].0, "opus");
        let _ = std::fs::remove_file(&ok_path);

        let bad_path =
            std::env::temp_dir().join(format!("kvguard-prices-bad-{}.json", std::process::id()));
        std::fs::write(
            &bad_path,
            r#"{"custom":{"input":1.0,"cache_write":1.0,"cache_read":2.0}}"#,
        )
        .unwrap();
        assert!(parse_overrides_file(&bad_path).is_err());
        let _ = std::fs::remove_file(&bad_path);
    }
}
