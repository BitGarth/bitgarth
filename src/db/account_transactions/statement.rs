use super::balance::load_account_meta;
use super::ledger_rebuild::{
    BitcoinCoverageCandidate, bitcoin_coverage_candidate,
    has_current_mempool_account_integration_success,
};
use super::page_query::decode_address_list;
use super::types::{
    parse_chain_status, parse_direction, parse_optional_split_amount,
    signed_balance_delta_from_split,
};
use crate::amounts::UnsignedAmount;
use crate::db::balance_reliability::{
    load_bitcoin_history_observed_tip, resolve_bitcoin_history_coverage_for_cap,
};
use crate::db::raw_ingestion::visit_account_mempool_heads;
use crate::db::{BitcoinAccountHistoryCoverage as Coverage, DbError, with_user_db};
use crate::exports::transaction_csv::{
    AddressDetails, BalanceBasis, CanonicalFacts, Input, Movement, Output, PublishedRow,
    RawEvidence, RawInput, RawOutput, SelectedRow, Selection, check_movement, resolve_details,
    select_rows,
};
use crate::models::{UserId, parse_datetime};
use crate::transactions::{ChainTransactionStatus as Status, TransactionCount, TxHash};
use crate::wallets::{BtcAddress, DigitalAssetAccountId, Network, RawBtcAddress, SyncedAssetId};
use rusqlite::{Connection, Row, params, types::FromSql};
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug)]
pub(crate) enum StatementLoadError {
    TooLarge,
    Invalid(&'static str),
    Database(DbError),
}

impl From<DbError> for StatementLoadError {
    fn from(error: DbError) -> Self {
        Self::Database(error)
    }
}

pub(crate) struct StatementSnapshot {
    pub network: Network,
    pub account_label: Option<String>,
    pub wallet_label: Option<String>,
    pub rows: Vec<PublishedRow>,
    pub selected: Vec<StatementEntry>,
    pub coverage: Coverage,
    pub syncing: bool,
    pub basis: BalanceBasis,
}

pub(crate) struct StatementEntry {
    pub position: SelectedRow,
    pub movement: Movement,
    pub details: AddressDetails,
    pub block_hash: Option<bitcoin::BlockHash>,
    pub fallback_time: bool,
}

fn invalid() -> DbError {
    DbError::new("Invalid stored Bitcoin transaction value")
}

fn query_error(error: rusqlite::Error) -> DbError {
    DbError::from_rusqlite_error("Failed to read Bitcoin statement", error)
}

fn field<T: FromSql>(row: &Row<'_>, index: usize) -> Result<T, DbError> {
    row.get(index).map_err(query_error)
}

fn address(raw: String, network: Network) -> Result<String, DbError> {
    BtcAddress::parse(&RawBtcAddress::new(raw), network)
        .map(|a| a.canonical().to_owned())
        .map_err(|_| invalid())
}

fn published_rows(
    conn: &Connection,
    account: DigitalAssetAccountId,
    network: Network,
    include_pending: bool,
) -> Result<Vec<PublishedRow>, DbError> {
    let mut statement = conn
        .prepare(
            "SELECT tx_hash, block_height, occurred_at, first_seen_at, balance_delta_hi,
                balance_delta_lo, balance_delta_negative, closing_balance_hi, closing_balance_lo,
                status, tx_type, from_addresses_json, to_addresses_json
         FROM account_transaction_ledger
         WHERE account_id = ?1 AND network = ?2 AND asset_id = 'bitcoin'
           AND (status = 'confirmed' OR (?3 AND status = 'pending'))",
        )
        .map_err(query_error)?;
    let mut rows = statement
        .query(params![
            account.to_string(),
            network.as_str(),
            include_pending
        ])
        .map_err(query_error)?;
    let mut ledger = Vec::new();
    while let Some(row) = rows.next().map_err(query_error)? {
        let addresses = |idx, name| {
            decode_address_list(&field::<String>(row, idx)?, name)?
                .into_iter()
                .map(|a| address(a, network))
                .collect::<Result<Vec<_>, DbError>>()
        };
        ledger.push(PublishedRow {
            txid: TxHash::parse(&field::<String>(row, 0)?).map_err(|_| invalid())?,
            block_height: field(row, 1)?,
            occurred_at: parse_datetime(&field::<String>(row, 2)?).map_err(|_| invalid())?,
            first_seen_at: parse_datetime(&field::<String>(row, 3)?).map_err(|_| invalid())?,
            balance_delta: signed_balance_delta_from_split(
                field(row, 4)?,
                field(row, 5)?,
                field(row, 6)?,
            )?,
            closing_balance: parse_optional_split_amount(
                field(row, 7)?,
                field(row, 8)?,
                "closing_balance",
            )?,
            status: parse_chain_status(&field::<String>(row, 9)?)?,
            direction: parse_direction(&field::<String>(row, 10)?)?,
            from_addresses: addresses(11, "from_addresses")?,
            to_addresses: addresses(12, "to_addresses")?,
        });
    }
    Ok(ledger)
}

#[derive(Default)]
struct AccountHistory {
    facts: HashMap<TxHash, CanonicalFacts>,
    confirmed_counts: HashMap<String, i64>,
}

fn canonical_history(
    conn: &Connection,
    account: DigitalAssetAccountId,
    network: Network,
) -> Result<AccountHistory, DbError> {
    let mut statement = conn.prepare(
        "WITH edges AS (
            SELECT a.id AS address_id, a.address, i.tx_id, i.input_index AS idx,
                   i.prev_tx_hash, i.prev_output_index, i.value_amount_hi, i.value_amount_lo
            FROM digital_asset_addresses a JOIN transaction_inputs i ON i.address_id = a.id
            WHERE a.account_id = ?1 AND a.network = ?2 AND a.asset_id = 'bitcoin'
            UNION ALL
            SELECT a.id, a.address, o.tx_id, o.output_index, NULL, NULL, o.value_amount_hi, o.value_amount_lo
            FROM digital_asset_addresses a JOIN transaction_outputs o ON o.address_id = a.id
            WHERE a.account_id = ?1 AND a.network = ?2 AND a.asset_id = 'bitcoin'
         )
         SELECT ct.tx_hash, ct.status, ct.block_height, ct.block_time, ct.block_hash,
                ct.fee_amount_hi, ct.fee_amount_lo, e.address_id, e.address, e.idx,
                e.prev_tx_hash, e.prev_output_index, e.value_amount_hi, e.value_amount_lo
         FROM edges e JOIN chain_transactions ct ON ct.id = e.tx_id
         WHERE ct.network = ?2 AND ct.asset_id = 'bitcoin'
         ORDER BY e.address_id, ct.tx_hash",
    ).map_err(query_error)?;
    let mut rows = statement
        .query(params![account.to_string(), network.as_str()])
        .map_err(query_error)?;
    let mut history = AccountHistory::default();
    let mut last_confirmed = None;
    while let Some(row) = rows.next().map_err(query_error)? {
        let txid = TxHash::parse(&field::<String>(row, 0)?).map_err(|_| invalid())?;
        let facts = history.facts.entry(txid.clone()).or_default();
        if facts.status.is_none() {
            facts.status = Some(parse_chain_status(&field::<String>(row, 1)?)?);
            facts.block_height = field(row, 2)?;
            facts.block_time =
                field::<Option<String>>(row, 3)?.and_then(|s| parse_datetime(&s).ok());
            facts.block_hash = field::<Option<String>>(row, 4)?.and_then(|s| s.parse().ok());
            // Bitcoin reconciliation stores a zero high part even for absent fees.
            facts.network_fee = match (field(row, 5)?, field(row, 6)?) {
                (Some(0), None) => None,
                (hi, lo) => parse_optional_split_amount(hi, lo, "fee")?,
            };
        }
        // A transaction may both spend and pay the same address many times.
        // Count each ordered (address, txid) pair once for the proof.
        if facts.status == Some(Status::Confirmed) {
            let key = (field::<String>(row, 7)?, txid);
            if last_confirmed.as_ref() != Some(&key) {
                *history.confirmed_counts.entry(key.0.clone()).or_default() += 1;
                last_confirmed = Some(key);
            }
        }
        let address = Some(address(field(row, 8)?, network)?);
        let index = field(row, 9)?;
        let value = parse_optional_split_amount(field(row, 12)?, field(row, 13)?, "value")?;
        if let Some(prev) = field::<Option<String>>(row, 10)? {
            facts.inputs.push(Input {
                index,
                address,
                value,
                owned: Some(true),
                prev_txid: Some(TxHash::parse(&prev).map_err(|_| invalid())?),
                prev_vout: Some(field(row, 11)?),
            });
        } else {
            facts.outputs.push(Output {
                index,
                address,
                value,
                owned: Some(true),
            });
        }
    }
    Ok(history)
}

fn active_sync(conn: &Connection, account: DigitalAssetAccountId) -> Result<bool, DbError> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM account_integration_sync_state
            WHERE account_id = ?1 AND integration_id = 'mempool'
              AND last_started_at IS NOT NULL AND (last_completed_at IS NULL OR last_started_at > last_completed_at)
            UNION ALL
            SELECT 1 FROM transaction_sync_state t
            JOIN digital_asset_addresses a ON a.id = t.address_id
            WHERE a.account_id = ?1 AND t.scope = 'address'
              AND (t.last_completed_at IS NULL OR t.last_started_at > t.last_completed_at)
        )",
        [account.to_string()], |r| r.get(0),
    ).map_err(query_error)
}

// A capped cursor is resumable history, not a running sync. Preserve
// independent sync signals even if the cap wins the display precedence.
fn coverage_feedback(
    conn: &Connection,
    account: DigitalAssetAccountId,
    candidate: BitcoinCoverageCandidate,
    count: TransactionCount,
    cap: TransactionCount,
    publication_lag: bool,
) -> Result<(Coverage, bool), DbError> {
    let mut coverage = candidate.coverage;
    let mut syncing = publication_lag || candidate.repair_pending || active_sync(conn, account)?;
    if let Coverage::Complete { coverage_height } = coverage {
        let tip = load_bitcoin_history_observed_tip(conn, account)?;
        let behind = tip.is_some_and(|height| height.value() > coverage_height.value());
        syncing |= behind;
        if behind || !has_current_mempool_account_integration_success(conn, account)? {
            coverage = Coverage::Syncing;
        }
    }
    if !candidate.repair_pending {
        coverage = resolve_bitcoin_history_coverage_for_cap(coverage, count, cap);
    }
    syncing |= coverage == Coverage::Syncing;
    if syncing && coverage != Coverage::Limited {
        coverage = Coverage::Syncing;
    }
    Ok((coverage, syncing))
}

pub(crate) fn load_statement_snapshot(
    user: UserId,
    account: DigitalAssetAccountId,
    selection: Selection,
    cap: TransactionCount,
    limit: usize,
) -> Result<StatementSnapshot, StatementLoadError> {
    use StatementLoadError::Invalid;

    let movement_error = |error| match error {
        crate::exports::transaction_csv::CsvError::InvalidData => {
            Invalid("published amount does not match inputs and outputs")
        }
        _ => Invalid("failed to calculate account movement"),
    };
    with_user_db(user, |conn| {
        let meta = load_account_meta(conn, account)?;
        if meta.asset_id != SyncedAssetId::Bitcoin {
            return Err(DbError::new("Expected a Bitcoin account").into());
        }
        let network = meta.network;
        let rows = published_rows(conn, account, network, selection.include_pending)
            .map_err(|_| Invalid("failed to read stored ledger values"))?;
        let history = canonical_history(conn, account, network)
            .map_err(|_| Invalid("failed to read stored transaction values"))?;
        let confirmed = || {
            history
                .facts
                .values()
                .filter(|f| f.status == Some(Status::Confirmed))
        };
        let candidate = bitcoin_coverage_candidate(
            conn,
            account,
            confirmed().any(|f| f.block_height.is_none()),
            true,
            |id| {
                Ok(history
                    .confirmed_counts
                    .get(id)
                    .copied()
                    .unwrap_or_default())
            },
        )?;
        let mut basis = BalanceBasis {
            incomplete: !matches!(candidate.coverage, Coverage::Complete { .. }),
            lagging: confirmed().count()
                != rows
                    .iter()
                    .filter(|r| r.status == Status::Confirmed)
                    .count(),
            ..BalanceBasis::from_ledger(&rows)
        };
        let mut movements = HashMap::new();
        let absent = CanonicalFacts::default();
        for row in rows.iter().filter(|row| row.status == Status::Confirmed) {
            let facts = history.facts.get(&row.txid).unwrap_or(&absent);
            let movement = check_movement(row, facts).map_err(movement_error)?;
            basis.lagging |= facts.status != Some(Status::Confirmed)
                || row.block_height != facts.block_height
                || movement.lagging;
            if movements.insert(&row.txid, movement).is_some() {
                return Err(Invalid("duplicate ledger transaction"));
            }
        }
        let positions = select_rows(&rows, selection, basis)
            .map_err(|_| Invalid("ledger ordering or balance continuity check failed"))?;
        let mut pending_lag = false;
        for row in positions
            .iter()
            .map(|p| &rows[p.index])
            .filter(|r| r.status == Status::Pending)
        {
            let facts = history.facts.get(&row.txid).unwrap_or(&absent);
            let movement = check_movement(row, facts).map_err(movement_error)?;
            pending_lag |= movement.lagging;
            if movements.insert(&row.txid, movement).is_some() {
                return Err(Invalid("duplicate ledger transaction"));
            }
        }
        let count = TransactionCount::from_u32(
            history
                .facts
                .len()
                .try_into()
                .map_err(|_| Invalid("transaction count out of range"))?,
        );
        let (coverage, syncing) = coverage_feedback(
            conn,
            account,
            candidate,
            count,
            cap,
            basis.lagging || pending_lag,
        )?;
        // Every row contains a 64-byte txid. Even the shortest position
        // (index, address, value, owned) exceeds 64 bytes after CSV and
        // response JSON escaping. The writer still checks the exact size.
        let mut remaining = (limit / 64)
            .checked_sub(positions.len())
            .ok_or(StatementLoadError::TooLarge)?;
        let mut positions = positions.into_iter();
        let mut selected = Vec::with_capacity(positions.len());
        let mut batch_size = 256;
        while positions.len() > 0 {
            let txids: Vec<_> = positions
                .as_slice()
                .iter()
                .take(batch_size)
                .map(|p| &rows[p.index].txid)
                .collect();
            let mut heads = HashMap::new();
            let mut raw_positions = 0;
            visit_account_mempool_heads(conn, account, network, &txids, |txid, source, bytes| {
                let evidence =
                    decode_payload(bytes, &txid, source, network).unwrap_or(RawEvidence::Malformed);
                // Many HD addresses can each supply the same full transaction.
                // Keep one observation per txid and make disagreement permanent.
                heads
                    .entry(txid)
                    .and_modify(|first| {
                        if *first != evidence {
                            *first = RawEvidence::Malformed;
                        }
                    })
                    .or_insert_with(|| {
                        if let RawEvidence::Transaction {
                            inputs, outputs, ..
                        } = &evidence
                        {
                            raw_positions += inputs.len() + outputs.len();
                        }
                        evidence
                    });
                txids.len() == 1 || raw_positions <= remaining
            })?;
            // Contradictory heads can collapse to a much smaller canonical
            // fallback. Only reject resolved details, never raw observations.
            if txids.len() > 1 && raw_positions > remaining {
                batch_size = txids.len() / 2;
                continue;
            }
            for position in positions.by_ref().take(txids.len()) {
                let row = &rows[position.index];
                let facts = history.facts.get(&row.txid).unwrap_or(&absent);
                let details = resolve_details(row, facts, heads.remove(&row.txid).as_slice());
                remaining = remaining
                    .checked_sub(details.inputs.len() + details.outputs.len())
                    .ok_or(StatementLoadError::TooLarge)?;
                let movement = movements
                    .remove(&row.txid)
                    .ok_or(Invalid("missing ledger movement"))?
                    .with_details(&details)
                    .map_err(|_| Invalid("failed to calculate account fee"))?;
                let confirmed = row.status == Status::Confirmed;
                let fallback_time = confirmed
                    && (facts.status != Some(Status::Confirmed)
                        || row.block_height != facts.block_height
                        || facts.block_time != Some(row.occurred_at));
                let block_hash = if confirmed && !fallback_time {
                    facts.block_hash
                } else {
                    None
                };
                selected.push(StatementEntry {
                    position,
                    movement,
                    details,
                    fallback_time,
                    block_hash,
                });
            }
        }
        Ok(StatementSnapshot {
            network,
            account_label: meta.label.filter(|s| !s.is_empty()),
            wallet_label: Some(meta.wallet_label).filter(|s| !s.is_empty()),
            rows,
            selected,
            coverage,
            syncing,
            basis,
        })
    })
}

#[derive(Deserialize)]
struct Payload {
    txid: String,
    #[serde(default)]
    vin: Vec<PayloadInput>,
    #[serde(default)]
    vout: Vec<PayloadOutput>,
}

#[derive(Deserialize)]
struct PayloadInput {
    #[serde(default)]
    is_coinbase: bool,
    txid: Option<String>,
    vout: Option<u32>,
    prevout: Option<PayloadOutput>,
}

#[derive(Deserialize)]
struct PayloadOutput {
    scriptpubkey: Option<String>,
    scriptpubkey_address: Option<String>,
    value: Option<u64>,
}

fn decode_payload(
    bytes: &[u8],
    expected: &TxHash,
    source: &str,
    network: Network,
) -> Result<RawEvidence, DbError> {
    let payload: Payload = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let txid = TxHash::parse(&payload.txid).map_err(|_| invalid())?;
    if &txid != expected {
        return Err(invalid());
    }
    let mut seen = false;
    let mut output = |o: PayloadOutput| -> Result<RawOutput, DbError> {
        let address = o
            .scriptpubkey_address
            .map(|s| address(s, network))
            .transpose()?;
        seen |= address.as_deref() == Some(source);
        Ok(RawOutput {
            address,
            value: o.value.map(|n| UnsignedAmount::from_u128(n.into())),
        })
    };
    let mut inputs = Vec::with_capacity(payload.vin.len());
    for input in payload.vin {
        inputs.push(if input.is_coinbase {
            if input.prevout.is_some()
                || input.vout.is_some_and(|v| v != u32::MAX)
                || input
                    .txid
                    .is_some_and(|s| s.len() != 64 || !s.bytes().all(|b| b == b'0'))
            {
                return Err(invalid());
            }
            RawInput::Coinbase
        } else {
            let prevout = input.prevout.map(&mut output).transpose()?;
            RawInput::Spend {
                prev_txid: input
                    .txid
                    .map(|s| TxHash::parse(&s).map_err(|_| invalid()))
                    .transpose()?,
                prev_vout: input.vout,
                value: prevout.as_ref().and_then(|o| o.value),
                address: prevout.and_then(|o| o.address),
            }
        });
    }
    let mut outputs = Vec::with_capacity(payload.vout.len());
    for entry in payload.vout {
        // A missing address is intrinsic only for a known addressless script.
        if entry.scriptpubkey_address.is_none() {
            let script =
                bitcoin::ScriptBuf::from_hex(entry.scriptpubkey.as_deref().ok_or_else(invalid)?)
                    .map_err(|_| invalid())?;
            if script.is_p2pkh() || script.is_p2sh() || script.is_witness_program() {
                return Err(invalid());
            }
        }
        outputs.push(output(entry)?);
    }
    if !seen {
        return Err(invalid());
    }
    Ok(RawEvidence::Transaction {
        txid,
        inputs,
        outputs,
    })
}
