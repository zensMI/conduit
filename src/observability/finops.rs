use serde::{Deserialize, Serialize};

const TOKENS_PER_CATALOG_TOOL: u64 = 180;
const TOKENS_PER_META_TOOL: u64 = 75;

const CLAUDE_USD_PER_1M_INPUT: f64 = 3.0;
const GEMINI_USD_PER_1M_INPUT: f64 = 1.50;
const GPT_USD_PER_1M_INPUT: f64 = 2.50;

/// Estimated prompt-token and USD cost savings achieved by Conduit's meta-tool routing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenSavingsReport {
    pub total_catalog_tools: usize,
    pub active_meta_tools: usize,
    pub sessions_or_calls: u64,
    pub baseline_tokens_per_turn: u64,
    pub conduit_tokens_per_turn: u64,
    pub saved_tokens_per_turn: u64,
    pub reduction_percent: f64,
    pub total_tokens_saved: u64,
    pub usd_saved_per_1k_turns_claude: f64,
    pub usd_saved_per_1k_turns_gemini: f64,
    pub usd_saved_per_1k_turns_gpt: f64,
}

/// Computes estimated prompt-token savings comparing loading all `total_catalog_tools`
/// (~180 tokens/tool) versus Conduit's `active_meta_tools` (~75 tokens/meta-tool).
pub fn compute_token_savings(
    total_catalog_tools: usize,
    active_meta_tools: usize,
    sessions_or_calls: u64,
) -> TokenSavingsReport {
    let baseline_tokens_per_turn =
        (total_catalog_tools as u64).saturating_mul(TOKENS_PER_CATALOG_TOOL);
    let conduit_tokens_per_turn = (active_meta_tools as u64).saturating_mul(TOKENS_PER_META_TOOL);
    let saved_tokens_per_turn = baseline_tokens_per_turn.saturating_sub(conduit_tokens_per_turn);

    let reduction_percent = if baseline_tokens_per_turn == 0 {
        0.0
    } else {
        (saved_tokens_per_turn as f64 / baseline_tokens_per_turn as f64) * 100.0
    };

    let saved_per_1k_turns_millions = (saved_tokens_per_turn as f64 * 1_000.0) / 1_000_000.0;

    TokenSavingsReport {
        total_catalog_tools,
        active_meta_tools,
        sessions_or_calls,
        baseline_tokens_per_turn,
        conduit_tokens_per_turn,
        saved_tokens_per_turn,
        reduction_percent,
        total_tokens_saved: saved_tokens_per_turn.saturating_mul(sessions_or_calls),
        usd_saved_per_1k_turns_claude: saved_per_1k_turns_millions * CLAUDE_USD_PER_1M_INPUT,
        usd_saved_per_1k_turns_gemini: saved_per_1k_turns_millions * GEMINI_USD_PER_1M_INPUT,
        usd_saved_per_1k_turns_gpt: saved_per_1k_turns_millions * GPT_USD_PER_1M_INPUT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_token_savings_calculates_tokens_reduction_and_usd() {
        // 100 catalog tools (18,000 tokens) vs 8 meta-tools (600 tokens) => 17,400 saved/turn.
        let report = compute_token_savings(100, 8, 50);
        assert_eq!(report.baseline_tokens_per_turn, 18_000);
        assert_eq!(report.conduit_tokens_per_turn, 600);
        assert_eq!(report.saved_tokens_per_turn, 17_400);
        assert_eq!(report.total_tokens_saved, 870_000);
        assert!((report.reduction_percent - (17_400.0 / 18_000.0) * 100.0).abs() < 1e-6);

        // 17.4M tokens saved per 1,000 turns:
        // Claude ($3/1M) = $52.20, Gemini ($1.50/1M) = $26.10, GPT ($2.50/1M) = $43.50.
        assert!((report.usd_saved_per_1k_turns_claude - 52.20).abs() < 1e-6);
        assert!((report.usd_saved_per_1k_turns_gemini - 26.10).abs() < 1e-6);
        assert!((report.usd_saved_per_1k_turns_gpt - 43.50).abs() < 1e-6);
    }

    #[test]
    fn compute_token_savings_handles_zero_catalog_tools_without_nan_or_underflow() {
        let report = compute_token_savings(0, 8, 10);
        assert_eq!(report.saved_tokens_per_turn, 0);
        assert_eq!(report.reduction_percent, 0.0);
        assert_eq!(report.usd_saved_per_1k_turns_claude, 0.0);
    }
}
