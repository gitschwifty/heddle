//! Accumulates per-turn token usage and computes totals.

use chrono::Utc;

use crate::types::Usage;

#[derive(Debug, Clone)]
pub struct TurnUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cost: Option<f64>,
    pub cached_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub timestamp: String,
    subagent: bool,
}

#[derive(Debug, Clone, Default)]
pub struct UsageTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
}

/// Session cache metrics. The read counters cover only calls with a usable
/// cache-read count and prompt total. Writes are reported independently.
#[derive(Debug, Clone, Default)]
pub struct PromptCacheUsage {
    cached_tokens: Option<u128>,
    pub write_tokens: Option<u128>,
    pub unclassified_prompt_tokens: u128,
    pub inconsistent_reads: usize,
    classified_prompt_tokens: u128,
}

impl PromptCacheUsage {
    pub(crate) fn record(&mut self, prompt: u64, reads: Option<u64>, writes: Option<u64>) {
        match reads {
            Some(reads) if reads <= prompt => {
                *self.cached_tokens.get_or_insert(0) += u128::from(reads);
                self.classified_prompt_tokens += u128::from(prompt);
            }
            _ => {
                self.unclassified_prompt_tokens += u128::from(prompt);
                self.inconsistent_reads += usize::from(reads.is_some());
            }
        }
        if let Some(writes) = writes {
            *self.write_tokens.get_or_insert(0) += u128::from(writes);
        }
    }

    pub fn uncached_tokens(&self) -> Option<u128> {
        self.cached_tokens
            .map(|cached| self.classified_prompt_tokens - cached)
    }

    pub fn cached_tokens(&self) -> Option<u128> {
        self.cached_tokens
    }

    pub fn hit_ratio(&self) -> Option<f64> {
        let cached = self.cached_tokens?;
        (self.classified_prompt_tokens > 0)
            .then(|| cached as f64 / self.classified_prompt_tokens as f64)
    }
}

#[derive(Debug, Default, Clone)]
pub struct CostTracker {
    turns: Vec<TurnUsage>,
}

impl CostTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_usage(&mut self, usage: &Usage) {
        self.record_usage(usage, false);
    }

    pub fn add_subagent_usage(&mut self, usage: &Usage) {
        self.record_usage(usage, true);
    }

    fn record_usage(&mut self, usage: &Usage, subagent: bool) {
        self.turns.push(TurnUsage {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
            cost: usage.cost,
            cached_tokens: usage.cached_tokens(),
            cache_write_tokens: usage.cache_write_tokens().or_else(|| {
                // Explicit zero-valued provider tiers are an observation in
                // the status view, even when the legacy usage event omits them.
                (usage.cache_creation_5m_input_tokens.is_some()
                    || usage.cache_creation_1h_input_tokens.is_some())
                .then_some(0)
            }),
            reasoning_tokens: usage
                .completion_tokens_details
                .as_ref()
                .and_then(|d| d.reasoning_tokens),
            timestamp: Utc::now().to_rfc3339(),
            subagent,
        });
    }

    pub fn usage_split(&self) -> (UsageTotals, UsageTotals) {
        let mut parent = UsageTotals::default();
        let mut children = UsageTotals::default();
        for turn in &self.turns {
            let total = if turn.subagent {
                &mut children
            } else {
                &mut parent
            };
            total.input_tokens += turn.prompt_tokens;
            total.output_tokens += turn.completion_tokens;
            if let Some(cost) = turn.cost {
                *total.cost_usd.get_or_insert(0.0) += cost;
            }
        }
        (parent, children)
    }

    pub fn prompt_cache_usage(&self) -> PromptCacheUsage {
        let mut cache = PromptCacheUsage::default();
        for turn in &self.turns {
            cache.record(
                turn.prompt_tokens,
                turn.cached_tokens,
                turn.cache_write_tokens,
            );
        }
        cache
    }

    pub fn total_input_tokens(&self) -> u64 {
        self.turns.iter().map(|t| t.prompt_tokens).sum()
    }

    pub fn total_output_tokens(&self) -> u64 {
        self.turns.iter().map(|t| t.completion_tokens).sum()
    }

    pub fn total_cost(&self) -> Option<f64> {
        let with_cost: Vec<f64> = self.turns.iter().filter_map(|t| t.cost).collect();
        if with_cost.is_empty() {
            None
        } else {
            Some(with_cost.iter().sum())
        }
    }

    pub fn breakdown(&self) -> &[TurnUsage] {
        &self.turns
    }

    pub fn is_over_budget(&self, limit: f64) -> bool {
        self.total_cost().map(|c| c > limit).unwrap_or(false)
    }

    pub fn reset(&mut self) {
        self.turns.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_read_ratio_is_weighted_over_reported_prompt_tokens() {
        let mut cache = PromptCacheUsage::default();
        cache.record(100, Some(20), Some(50));
        cache.record(300, Some(180), None);
        cache.record(150, None, Some(0));
        assert_eq!(cache.cached_tokens, Some(200));
        assert_eq!(cache.uncached_tokens(), Some(200));
        assert_eq!(cache.hit_ratio(), Some(0.5));
        assert_eq!(cache.write_tokens, Some(50));
        assert_eq!(cache.unclassified_prompt_tokens, 150);
    }

    #[test]
    fn cache_status_distinguishes_missing_zero_and_invalid_reports() {
        let mut cache = PromptCacheUsage::default();
        cache.record(0, None, None);
        assert_eq!(cache.cached_tokens, None);
        assert_eq!(cache.uncached_tokens(), None);
        assert_eq!(cache.write_tokens, None);
        assert_eq!(cache.hit_ratio(), None);

        cache.record(0, Some(0), Some(0));
        assert_eq!(cache.cached_tokens, Some(0));
        assert_eq!(cache.uncached_tokens(), Some(0));
        assert_eq!(cache.write_tokens, Some(0));
        assert_eq!(cache.hit_ratio(), None);

        cache.record(2, Some(5), None);
        assert_eq!(cache.unclassified_prompt_tokens, 2);
        assert_eq!(cache.inconsistent_reads, 1);
        assert_eq!(cache.hit_ratio(), None);
        cache.record(10, Some(0), None);
        assert_eq!(cache.uncached_tokens(), Some(10));
        assert_eq!(cache.hit_ratio(), Some(0.0));
    }

    #[test]
    fn cache_summary_includes_normalized_child_usage_and_zero_write_tiers() {
        let mut tracker = CostTracker::new();
        tracker.add_usage(&Usage {
            prompt_tokens: 10,
            ..Usage::default()
        });
        tracker.add_subagent_usage(&Usage {
            prompt_tokens: 40,
            cache_read_input_tokens: Some(10),
            cache_creation_5m_input_tokens: Some(0),
            ..Usage::default()
        });
        let cache = tracker.prompt_cache_usage();
        assert_eq!(cache.cached_tokens(), Some(10));
        assert_eq!(cache.uncached_tokens(), Some(30));
        assert_eq!(cache.hit_ratio(), Some(0.25));
        assert_eq!(cache.write_tokens, Some(0));
        assert_eq!(cache.unclassified_prompt_tokens, 10);
    }
}
