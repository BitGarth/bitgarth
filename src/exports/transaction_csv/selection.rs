use super::CsvError;
use crate::amounts::UnsignedAmount;
use crate::exports::bitcoin::{
    BitcoinStep, order_bitcoin_native_transactions, verify_native_ledger_chain,
};
use crate::models::UserTimezone;
use crate::report_dates::LocalReportDateRange;
use crate::transactions::{AccountTransactionDirection, ChainTransactionStatus, TxHash};
use jiff::{Timestamp, Zoned, civil::Date};

pub(crate) struct PublishedRow {
    pub txid: TxHash,
    pub block_height: Option<i64>,
    pub occurred_at: Timestamp,
    pub first_seen_at: Timestamp,
    pub balance_delta: i128,
    pub closing_balance: Option<UnsignedAmount>,
    pub status: ChainTransactionStatus,
    pub direction: AccountTransactionDirection,
    pub from_addresses: Vec<String>,
    pub to_addresses: Vec<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct Selection {
    pub range: Option<LocalReportDateRange>,
    pub timezone: UserTimezone,
    pub include_pending: bool,
}

pub(crate) struct SelectedRow {
    pub index: usize,
    pub timestamp: Zoned,
    pub balance: Option<UnsignedAmount>,
    pub date_order_blank: bool,
}

/// Independent causes for suppressing assertions, including on an empty export.
/// A routine sync in progress by itself is not evidence of publication lag.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct BalanceBasis {
    pub incomplete: bool,
    pub lagging: bool,
    pub unavailable: bool,
}

impl BalanceBasis {
    pub(crate) const PROVEN: Self = Self {
        incomplete: false,
        lagging: false,
        unavailable: false,
    };

    pub(crate) fn from_ledger(rows: &[PublishedRow]) -> Self {
        Self {
            unavailable: rows.iter().any(|r| {
                r.status == ChainTransactionStatus::Confirmed && r.closing_balance.is_none()
            }),
            ..Self::PROVEN
        }
    }
}

pub(crate) fn select_rows(
    rows: &[PublishedRow],
    selection: Selection,
    basis: BalanceBasis,
) -> Result<Vec<SelectedRow>, CsvError> {
    let mut confirmed = Vec::new();
    let mut pending = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        match row.status {
            ChainTransactionStatus::Confirmed => confirmed.push(index),
            ChainTransactionStatus::Pending if selection.include_pending => pending.push(index),
            _ => {}
        }
    }

    let proven = basis == BalanceBasis::PROVEN && !BalanceBasis::from_ledger(rows).unavailable;
    if proven {
        let steps: Vec<_> = confirmed
            .iter()
            .map(|&index| {
                let row = &rows[index];
                BitcoinStep {
                    txid: row.txid.as_str(),
                    block_height: row.block_height,
                    occurred_at: row.occurred_at,
                    balance_delta: row.balance_delta,
                    closing_balance: row.closing_balance,
                }
            })
            .collect();
        let order = order_bitcoin_native_transactions(&steps).map_err(|_| CsvError::InvalidData)?;
        verify_native_ledger_chain(&steps, &order).map_err(|_| CsvError::InvalidData)?;
        confirmed = order.into_iter().map(|i| confirmed[i]).collect();
    } else {
        confirmed.sort_unstable_by_key(|&index| {
            let row = &rows[index];
            (row.block_height.is_none(), row.block_height, &row.txid)
        });
    }

    let zone = selection.timezone.zone();
    let mut selected: Vec<_> = confirmed
        .into_iter()
        .map(|index| SelectedRow {
            index,
            timestamp: rows[index].occurred_at.to_zoned(zone.clone()),
            balance: if proven {
                rows[index].closing_balance
            } else {
                None
            },
            date_order_blank: false,
        })
        .collect();
    if proven {
        blank_date_inversions(&mut selected);
    }

    pending.sort_unstable_by_key(|&index| (rows[index].first_seen_at, &rows[index].txid));
    selected.extend(pending.into_iter().map(|index| SelectedRow {
        index,
        timestamp: rows[index].first_seen_at.to_zoned(zone.clone()),
        balance: None,
        date_order_blank: false,
    }));
    if let Some(range) = selection.range {
        selected.retain(|row| (range.from()..=range.to()).contains(&row.timestamp.date()));
    }
    Ok(selected)
}

// hledger checks by local date, retaining input order within a day. Either
// endpoint of a date inversion can fall outside the requested period.
fn blank_date_inversions(rows: &mut [SelectedRow]) {
    let mut latest = Date::MIN;
    for row in rows.iter_mut() {
        let date = row.timestamp.date();
        row.date_order_blank = date < latest;
        latest = latest.max(date);
    }
    let mut earliest = Date::MAX;
    for row in rows.iter_mut().rev() {
        let date = row.timestamp.date();
        row.date_order_blank |= date > earliest;
        if row.date_order_blank {
            row.balance = None;
        }
        earliest = earliest.min(date);
    }
}
