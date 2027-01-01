use crate::amounts::UnsignedAmount;
use std::collections::HashMap;

#[derive(Clone, Copy)]
pub(super) struct BitcoinStep<'a> {
    pub(super) txid: &'a str,
    pub(super) block_height: Option<i64>,
    pub(super) occurred_at: jiff::Timestamp,
    pub(super) balance_delta: i128,
    pub(super) closing_balance: Option<UnsignedAmount>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ChainError {
    MissingClosing,
    ClosingOutOfRange,
    OpeningOverflow,
    NegativeOpening,
    BalanceOverflow,
    Unreachable,
    Desync,
}

impl std::fmt::Display for ChainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MissingClosing => "confirmed row missing closing balance",
            Self::ClosingOutOfRange => "closing balance out of range",
            Self::OpeningOverflow => "implied opening overflow",
            Self::NegativeOpening => "negative implied opening",
            Self::BalanceOverflow => "balance overflow",
            Self::Unreachable => "cannot order all transactions",
            Self::Desync => "balance desync",
        })
    }
}

impl BitcoinStep<'_> {
    fn closing(self) -> Result<i128, ChainError> {
        let amount = self.closing_balance.ok_or(ChainError::MissingClosing)?;
        i128::try_from(amount.value()).map_err(|_| ChainError::ClosingOutOfRange)
    }

    pub(super) fn implied_opening(self) -> Result<i128, ChainError> {
        let opening = self
            .closing()?
            .checked_sub(self.balance_delta)
            .ok_or(ChainError::OpeningOverflow)?;
        if opening < 0 {
            return Err(ChainError::NegativeOpening);
        }
        Ok(opening)
    }
}

/// Follow each block's balance edges from the previous closing, starting at zero.
/// A traversal can exhaust all edges even when they do not form a continuous
/// path, so callers must verify the returned order before exporting.
pub(super) fn order_bitcoin_native_transactions(
    rows: &[BitcoinStep<'_>],
) -> Result<Vec<usize>, ChainError> {
    let mut indices: Vec<_> = (0..rows.len()).collect();
    indices.sort_by_key(|&index| {
        let row = rows[index];
        (row.block_height, row.occurred_at, row.txid)
    });

    let mut balance = 0;
    let mut order = Vec::with_capacity(rows.len());
    for block in indices.chunk_by(|&a, &b| rows[a].block_height == rows[b].block_height) {
        let mut outgoing = HashMap::<i128, Vec<usize>>::new();
        for &index in block.iter().rev() {
            outgoing
                .entry(rows[index].implied_opening()?)
                .or_default()
                .push(index);
        }
        let start = order.len();
        let mut stack = vec![(balance, None)];
        while let Some(&(current, _)) = stack.last() {
            if let Some(index) = outgoing.get_mut(&current).and_then(Vec::pop) {
                stack.push((rows[index].closing()?, Some(index)));
            } else if let Some((_, Some(index))) = stack.pop() {
                order.push(index);
            }
        }
        if order.len() - start != block.len() {
            return Err(ChainError::Unreachable);
        }
        balance = rows[order[start]].closing()?;
        order[start..].reverse();
    }
    Ok(order)
}

/// Check the complete Bitcoin ledger before selecting a period or hiding balances.
pub(super) fn verify_native_ledger_chain(
    rows: &[BitcoinStep<'_>],
    order: &[usize],
) -> Result<(), ChainError> {
    verify_native_ledger_from(order.iter().map(|&index| rows[index]), 0)
}

pub(super) fn verify_native_ledger_from<'a>(
    rows: impl IntoIterator<Item = BitcoinStep<'a>>,
    mut balance: i128,
) -> Result<(), ChainError> {
    for row in rows {
        balance = balance
            .checked_add(row.balance_delta)
            .ok_or(ChainError::BalanceOverflow)?;
        if balance != row.closing()? {
            return Err(ChainError::Desync);
        }
    }
    Ok(())
}
