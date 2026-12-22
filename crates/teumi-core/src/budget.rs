//! Budget governor — LEDGER item C2.
//!
//! Tracks cumulative usage for one task run and performs pre-flight
//! input-token checks per turn, tripping [`crate::Error::Budget`] with an
//! actionable message when a cap is hit. Provider-reported usage is ground
//! truth and is folded in via [`BudgetGovernor::feed_turn`] after every turn;
//! estimates ([`crate::estimate_tokens`]) are only used for pre-flight checks.

use crate::{Error, Result, Usage};

/// Tracks token spend for one task run against two caps:
///
/// - `max_input_tokens`: per-turn cap on the assembled context (pre-flight
///   estimate), enforced by [`BudgetGovernor::check_input`].
/// - `max_total_tokens`: cumulative cap on provider-reported usage for the
///   whole run, observed with [`BudgetGovernor::exceeded`].
#[derive(Clone, Debug)]
pub struct BudgetGovernor {
    max_total_tokens: u64,
    cumulative: u64,
    /// Count usage by price weight ([`cost_weighted_tokens`]) instead of
    /// [`Usage::total`]. Delegated children only; the lead counts raw tokens.
    weighted: bool,
}

/// Weight of a cache-read input token against an uncached one (providers
/// bill cache reads at about a tenth of the input price).
pub const CACHE_READ_WEIGHT_TENTHS: u64 = 1;
/// Weight of an output token against an uncached input token: the
/// output/input list-price ratio of every current Anthropic model (OpenAI and
/// Google models sit between 4 and 8).
pub const OUTPUT_WEIGHT: u64 = 5;

/// One turn's usage in uncached-input-token equivalents, the unit a
/// delegated child's budget is counted in: uncached input x1 (cache writes
/// are folded into `input_tokens` by the providers and count x1, a little
/// under their 1.25x price), cache reads x0.1, output x[`OUTPUT_WEIGHT`].
/// A turn that re-sends a large cached context therefore costs about a tenth
/// of its raw size, which is what it costs in money.
pub fn cost_weighted_tokens(usage: &Usage) -> u64 {
    let cached = usage.cached_input_tokens.min(usage.input_tokens);
    let uncached = usage.input_tokens - cached;
    uncached
        .saturating_add(cached.saturating_mul(CACHE_READ_WEIGHT_TENTHS) / 10)
        .saturating_add(usage.output_tokens.saturating_mul(OUTPUT_WEIGHT))
}

impl BudgetGovernor {
    /// Create a governor for one task run with the cumulative cap. The
    /// per-turn input cap is chosen per call (the model's window, not a
    /// governor field - Phase 5i) and passed to [`Self::check_input_with_cap`].
    pub fn new(max_total_tokens: u64) -> Self {
        Self {
            max_total_tokens,
            cumulative: 0,
            weighted: false,
        }
    }

    /// A governor that counts usage by price weight
    /// ([`cost_weighted_tokens`]): a delegated child's budget.
    pub fn new_weighted(max_total_tokens: u64) -> Self {
        Self {
            weighted: true,
            ..Self::new(max_total_tokens)
        }
    }

    /// Fold one provider-reported turn usage into the cumulative total.
    /// Counts [`Usage::total`] (input + output as reported), or the
    /// price-weighted equivalent for a weighted governor.
    pub fn feed_turn(&mut self, usage: Usage) {
        let counted = if self.weighted {
            cost_weighted_tokens(&usage)
        } else {
            usage.total()
        };
        self.cumulative = self.cumulative.saturating_add(counted);
    }

    /// Fold usage a delegated child spent behind a tool call. It always
    /// counts by price weight, also on the lead's raw governor: a partner
    /// within its own weighted budget re-reads mostly cached context, and
    /// counting that raw would stop the lead's run on cheap tokens. The
    /// run's spend cap still prices every token.
    pub fn feed_delegated(&mut self, usage: Usage) {
        self.cumulative = self.cumulative.saturating_add(cost_weighted_tokens(&usage));
    }

    /// Pre-flight check: reject a turn whose assembled-context estimate
    /// exceeds the per-turn input cap. The error names both numbers so the
    /// operator can act on it.
    /// Check against an explicit cap (Phase 5i): the selected model's
    /// window, not the global config cap.
    pub fn check_input_with_cap(&self, estimated_input_tokens: u64, cap: u64) -> Result<()> {
        if estimated_input_tokens > cap {
            return Err(Error::Budget(format!(
                "turn context ~{estimated_input_tokens} est. tokens exceeds cap {cap} — \
                 compact or raise the cap"
            )));
        }
        Ok(())
    }

    /// Total provider-reported tokens accumulated so far.
    pub fn cumulative(&self) -> u64 {
        self.cumulative
    }

    /// Tokens left under the cumulative cap (saturates at 0).
    pub fn remaining(&self) -> u64 {
        self.max_total_tokens.saturating_sub(self.cumulative)
    }

    /// Whether cumulative reported usage has passed the total cap.
    pub fn exceeded(&self) -> bool {
        self.cumulative > self.max_total_tokens
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_turn_accumulates_and_remaining_shrinks() {
        let mut governor = BudgetGovernor::new(1000);
        assert_eq!(governor.cumulative(), 0);
        assert_eq!(governor.remaining(), 1000);

        governor.feed_turn(Usage {
            input_tokens: 300,
            output_tokens: 100,
            cached_input_tokens: 0,
        });
        assert_eq!(governor.cumulative(), 400);
        assert_eq!(governor.remaining(), 600);

        governor.feed_turn(Usage {
            input_tokens: 700,
            output_tokens: 50,
            cached_input_tokens: 0,
        });
        assert_eq!(governor.cumulative(), 1150);
        assert_eq!(governor.remaining(), 0); // saturating, never underflows
        assert!(governor.exceeded());
    }

    #[test]
    fn check_input_trips_at_cap_with_actionable_error() {
        let governor = BudgetGovernor::new(10_000);
        assert!(governor.check_input_with_cap(2048, 2048).is_ok());

        let err = governor.check_input_with_cap(2049, 2048).unwrap_err();
        match err {
            Error::Budget(message) => {
                assert!(
                    message.contains("2049"),
                    "error should name the estimate: {message}"
                );
                assert!(
                    message.contains("2048"),
                    "error should name the cap: {message}"
                );
            }
            other => panic!("expected Error::Budget, got: {other}"),
        }
    }

    #[test]
    fn weighted_governor_counts_cache_reads_at_a_tenth() {
        // 100k prompt tokens of which 90k are cache reads, 1k output.
        let usage = Usage {
            input_tokens: 100_000,
            output_tokens: 1_000,
            cached_input_tokens: 90_000,
        };
        assert_eq!(cost_weighted_tokens(&usage), 10_000 + 9_000 + 5_000);
        let mut weighted = BudgetGovernor::new_weighted(1_000_000);
        weighted.feed_turn(usage);
        assert_eq!(weighted.cumulative(), 24_000);
        // The lead's governor still counts every raw token.
        let mut raw = BudgetGovernor::new(1_000_000);
        raw.feed_turn(usage);
        assert_eq!(raw.cumulative(), 101_000);
        // A child's spend folded into the lead counts by weight.
        raw.feed_delegated(usage);
        assert_eq!(raw.cumulative(), 101_000 + 24_000);
        // Corrupt data (cached > input) never underflows.
        let odd = Usage {
            input_tokens: 10,
            output_tokens: 0,
            cached_input_tokens: 50,
        };
        assert_eq!(cost_weighted_tokens(&odd), 1);
    }

    #[test]
    fn exceeded_trips_only_past_cap() {
        let mut governor = BudgetGovernor::new(100);
        governor.feed_turn(Usage {
            input_tokens: 60,
            output_tokens: 40,
            cached_input_tokens: 0,
        });
        assert_eq!(governor.cumulative(), 100);
        assert!(!governor.exceeded(), "exactly at the cap is not over it");

        governor.feed_turn(Usage {
            input_tokens: 1,
            output_tokens: 0,
            cached_input_tokens: 0,
        });
        assert!(governor.exceeded());
    }
}
