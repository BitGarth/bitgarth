//! Instance-wide outcomes of remote lookups made on behalf of the UI.
use crate::integrations::coingecko::client::CoingeckoError;
use dioxus::logger::tracing;
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Operation {
    CurrentPrice,
    Detail,
    Catalog,
}

impl Operation {
    fn label(self) -> &'static str {
        match self {
            Self::CurrentPrice => "current_price",
            Self::Detail => "detail",
            Self::Catalog => "catalog",
        }
    }

    pub(super) fn record(self, issue: LookupIssue) {
        let category = match issue {
            LookupIssue::AccessRevoked => return,
            LookupIssue::Failed(category) => category,
            LookupIssue::Deferred => "deferred",
        };
        tracing::debug!(
            provider = "coingecko",
            operation = self.label(),
            category,
            "interactive lookup incomplete"
        );
        let mut counts = COUNTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = counts.entry(self).or_default();
        if issue == LookupIssue::Deferred {
            entry.deferred += 1;
        } else {
            entry.failed += 1;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LookupIssue {
    Failed(&'static str),
    Deferred,
    AccessRevoked,
}

impl From<CoingeckoError> for LookupIssue {
    fn from(error: CoingeckoError) -> Self {
        match error {
            CoingeckoError::AccessRevoked => Self::AccessRevoked,
            CoingeckoError::Paced { .. }
            | CoingeckoError::Cooldown { .. }
            | CoingeckoError::ProviderCooldown { .. } => Self::Deferred,
            error if error.is_rate_limited() => Self::Deferred,
            CoingeckoError::Transport(failure) => Self::Failed(failure.kind_label()),
            CoingeckoError::ScheduleUnavailable => Self::Failed("schedule_unavailable"),
            CoingeckoError::Decode(_) => Self::Failed("invalid_response"),
            _ => Self::Failed("provider_response"),
        }
    }
}

#[derive(Default)]
struct Counts {
    failed: u64,
    deferred: u64,
}

static COUNTS: Mutex<BTreeMap<Operation, Counts>> = Mutex::new(BTreeMap::new());

pub(crate) fn flush_summary() {
    let snapshot = std::mem::take(
        &mut *COUNTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    for (op, Counts { failed, deferred }) in snapshot {
        let operation = op.label();
        if failed > 0 {
            tracing::warn!(
                provider = "coingecko",
                operation,
                failed,
                deferred,
                "interactive lookup summary"
            );
        } else {
            tracing::info!(
                provider = "coingecko",
                operation,
                failed,
                deferred,
                "interactive lookup summary"
            );
        }
    }
}
