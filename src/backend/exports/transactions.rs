use crate::models::UserTimezone;
use crate::wallets::WalletAccountId;
use serde::{Deserialize, Serialize};

pub(crate) const TRANSACTION_CSV_HEADER: &str = concat!(
    "date,description,amount,currency,balance,txid,amount_excluding_fee,fee,network_fee,",
    "transaction_status,direction,timestamp,block_height,block_hash,network,account_id,",
    "account_label,wallet_label,label,category,owned_input_total,owned_output_total,",
    "fiat_currency,fiat_rate,fiat_source,fiat_amount,fiat_amount_excluding_fee,fiat_fee,",
    "address_detail,input_addresses,output_addresses,inputs_json,outputs_json\r\n"
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TransactionExportRequest {
    pub account_id: WalletAccountId,
    pub from: Option<String>,
    pub to: Option<String>,
    #[serde(default)]
    pub include_pending: bool,
}

#[cfg(all(feature = "server", any(test, not(feature = "desktop"))))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TransactionDownload {
    pub file_name: String,
    pub csv: String,
    pub summary: TransactionSummary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TransactionSummary {
    pub account_id: WalletAccountId,
    pub from: Option<String>,
    pub to: Option<String>,
    pub timezone: UserTimezone,
    pub plaintext: bool,
    pub include_pending: bool,
    pub rows: usize,
    pub pending_rows: usize,
    pub history_coverage: HistoryCoverage,
    pub balance_reliability: BalanceCounts,
    pub date_order_blank_balances: usize,
    pub partial_address_rows: usize,
    pub fallback_time_rows: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HistoryCoverage {
    Complete,
    Limited,
    Syncing,
    Unscanned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub(crate) struct BalanceCounts {
    #[serde(rename = "final")]
    pub final_count: usize,
    pub unknown: usize,
}

#[cfg(all(feature = "server", any(test, not(feature = "desktop"))))]
pub(crate) mod server {
    use super::*;
    use crate::backend::ApiErrorEnvelope;
    use crate::backend::transaction_values::{
        ResolvedQuote, TransactionPrices, resolve_transaction_prices,
    };
    use crate::db::{
        self, BitcoinAccountHistoryCoverage as Coverage, StatementSnapshot, WalletAccountRecordKind,
    };
    use crate::exports::transaction_csv::{
        AddressDetail, CsvError, FiatValues, Movement, Selection, StatementRow, StatementStatus,
        write_csv,
    };
    use crate::models::{CurrencyCode, FieldErrors, UserId};
    use crate::report_dates::LocalReportDateRange;
    use crate::transactions::{ChainTransactionStatus as Status, TransactionCount};
    use crate::wallets::{DigitalAssetAccountId, SyncedAssetId};
    use jiff::{Timestamp, civil::Date};
    use rust_decimal::Decimal;
    use std::io::{self, Write};

    #[cfg(not(bitgarth_db_unit_only))]
    const DOWNLOAD_LIMIT: usize = 64 * 1024 * 1024;

    #[cfg(all(test, not(bitgarth_db_unit_only)))]
    tokio::task_local! {
        pub(crate) static TEST_DOWNLOAD_LIMIT: usize;
    }

    // Never log database errors or panic payloads. Both may contain private data.
    fn failure(
        user_id: UserId,
        account_id: WalletAccountId,
        reason: &'static str,
        panicked: Option<bool>,
    ) -> ApiErrorEnvelope {
        tracing::error!(
            %user_id, %account_id, reason, panicked,
            "exports: transaction CSV download failed"
        );
        ApiErrorEnvelope::internal()
    }

    // Dropping an HTTP request can't cancel a running blocking task. Keep the
    // authorization lease alive through the private work, even on disconnect.
    #[cfg(not(bitgarth_db_unit_only))]
    pub(crate) async fn serve_download(
        user: UserId,
        request: TransactionExportRequest,
        lease: impl Send + 'static,
    ) -> axum::response::Response {
        use crate::backend::pairing::api_error;
        use axum::response::IntoResponse;
        use tracing::instrument::WithSubscriber as _;

        let account = request.account_id;
        let operation = async move {
            let result = export_transactions_for_user(user, request).await;
            drop(lease);
            match result {
                Ok(download) => axum::Json(download).into_response(),
                Err(error) => api_error(error),
            }
        };
        #[cfg(test)]
        let operation = TEST_DOWNLOAD_LIMIT.scope(download_limit(), operation);
        crate::runtime_context::spawn_with_current_runtime_context(
            operation.with_current_subscriber(),
        )
        .await
        .unwrap_or_else(|error| {
            api_error(failure(
                user,
                account,
                "download task failed",
                Some(error.is_panic()),
            ))
        })
    }

    #[cfg(not(bitgarth_db_unit_only))]
    fn download_limit() -> usize {
        #[cfg(test)]
        if let Ok(limit) = TEST_DOWNLOAD_LIMIT.try_with(|limit| *limit) {
            return limit;
        }
        DOWNLOAD_LIMIT
    }

    #[cfg(not(bitgarth_db_unit_only))]
    async fn export_transactions_for_user(
        user: UserId,
        request: TransactionExportRequest,
    ) -> Result<crate::backend::TransactionDownload, ApiErrorEnvelope> {
        let account = request.account_id;
        let now = Timestamp::now();
        let limit = download_limit();
        #[cfg(any(test, feature = "dev-config"))]
        let runtime = crate::runtime_context::current_runtime_context();
        let subscriber = tracing::dispatcher::get_default(Clone::clone);
        tokio::task::spawn_blocking(move || {
            #[cfg(any(test, feature = "dev-config"))]
            let _guard = runtime.map(crate::runtime_context::push_default_runtime_context);
            tracing::dispatcher::with_default(&subscriber, || {
                build_statement(user, request, now, limit)
            })
        })
        .await
        .map_err(|error| {
            failure(
                user,
                account,
                "statement worker failed",
                Some(error.is_panic()),
            )
        })?
    }

    fn too_large() -> ApiErrorEnvelope {
        validation("Export too large. Choose a shorter period.")
    }

    fn check_encoded_size(
        user: UserId,
        download: &TransactionDownload,
        limit: usize,
    ) -> Result<(), ApiErrorEnvelope> {
        struct Remaining(usize);

        impl Write for Remaining {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0 = self
                    .0
                    .checked_sub(bytes.len())
                    .ok_or(io::ErrorKind::FileTooLarge)?;
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        // Axum Json uses the same compact serializer. Count bytes without a second buffer.
        serde_json::to_writer(Remaining(limit), download).map_err(|error| {
            if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
                too_large()
            } else {
                failure(
                    user,
                    download.summary.account_id,
                    "response encoding failed",
                    None,
                )
            }
        })
    }

    fn validation(message: &str) -> ApiErrorEnvelope {
        ApiErrorEnvelope::validation(message, FieldErrors::new())
    }

    impl TransactionExportRequest {
        fn period(&self) -> Result<Option<LocalReportDateRange>, ApiErrorEnvelope> {
            let invalid = || validation("Choose a valid date range using YYYY-MM-DD.");
            let parse = |text: &str| {
                text.parse::<Date>()
                    .ok()
                    .filter(|date| text.len() == 10 && text == date.to_string())
                    .ok_or_else(invalid)
            };
            Ok(match (&self.from, &self.to) {
                (None, None) => None,
                (Some(from), Some(to)) => Some(
                    LocalReportDateRange::new(parse(from)?, parse(to)?).map_err(|_| invalid())?,
                ),
                _ => return Err(invalid()),
            })
        }
    }

    fn file_name(
        account: WalletAccountId,
        label: Option<&str>,
        selection: Selection,
        now: Timestamp,
    ) -> String {
        let mut slug = label
            .unwrap_or_default()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("-")
            .to_ascii_lowercase();
        slug.truncate(64);
        if slug.ends_with('-') {
            slug.pop();
        }
        if slug.is_empty() {
            slug = format!("account-{account}");
        }
        let suffix = match selection.range {
            Some(range) => match range.full_calendar_year() {
                Some(year) => format!("{year:04}"),
                None => format!("{}_{}", range.from(), range.to()),
            },
            None => selection.timezone.local_date(now).to_string(),
        };
        format!("{slug}-bitcoin-{suffix}.csv")
    }

    // Decimal multiplication can round an almost-half-cent up to a tie.
    // Keep the exact quotient and remainder until rounding to minor units.
    fn minor_units(sats: u128, mantissa: u128, divisor: u128) -> Option<(u128, u128)> {
        if let Some(product) = sats.checked_mul(mantissa) {
            return Some((product / divisor, product % divisor));
        }
        // For a wide product, bring down one decimal digit at a time.
        // The remainder is below 10^36 and the mantissa fits in 96 bits.
        let (whole, remainder) = minor_units(sats / 10, mantissa, divisor)?;
        let tail = remainder * 10 + (sats % 10) * mantissa;
        Some((
            whole.checked_mul(10)?.checked_add(tail / divisor)?,
            tail % divisor,
        ))
    }

    fn price_movement(
        movement: &Movement,
        quote: ResolvedQuote,
        currency: CurrencyCode,
    ) -> Result<FiatValues, CsvError> {
        let digits = u32::try_from(currency.decimal_places()).map_err(|_| CsvError::Arithmetic)?;
        let divisor = 10_u128.pow(8 + quote.rate.scale() - digits);
        let mantissa = quote.rate.mantissa();
        let value = |sats: i128| {
            let (whole, remainder) =
                minor_units(sats.unsigned_abs(), mantissa.unsigned_abs(), divisor)
                    .ok_or(CsvError::Arithmetic)?;
            let mut rounded = whole
                .checked_add(u128::from(remainder >= divisor / 2))
                .ok_or(CsvError::Arithmetic)?;
            // Drop redundant zeros so a large whole amount can still fit Decimal.
            let mut scale = digits;
            while scale > 0 && rounded.is_multiple_of(10) {
                rounded /= 10;
                scale -= 1;
            }
            let amount = i128::try_from(rounded).map_err(|_| CsvError::Arithmetic)?;
            let signed = if (sats < 0) != (mantissa < 0) {
                -amount
            } else {
                amount
            };
            Decimal::try_from_i128_with_scale(signed, scale).map_err(|_| CsvError::Arithmetic)
        };
        Ok(FiatValues {
            rate: quote.rate,
            source: quote.source,
            amount: value(movement.amount)?,
            amount_excluding_fee: movement.amount_excluding_fee.map(value).transpose()?,
            fee: movement
                .fee
                .map(|fee| value(i128::try_from(fee.value()).map_err(|_| CsvError::Arithmetic)?))
                .transpose()?,
        })
    }

    fn summary(
        request: &TransactionExportRequest,
        timezone: UserTimezone,
        snapshot: &StatementSnapshot,
    ) -> TransactionSummary {
        let mut warnings = Vec::new();
        let history_coverage = match snapshot.coverage {
            Coverage::Complete { .. } => HistoryCoverage::Complete,
            Coverage::Syncing => HistoryCoverage::Syncing,
            Coverage::Limited => {
                warnings.push(
                    "Your plan’s history limit was reached. Some transactions may be missing."
                        .into(),
                );
                HistoryCoverage::Limited
            }
            Coverage::Unscanned => {
                warnings.push(
                    "This account has not been fully scanned. Some transactions may be missing."
                        .into(),
                );
                HistoryCoverage::Unscanned
            }
        };
        if snapshot.syncing {
            warnings.push("History is still syncing. Some transactions may be missing.".into());
        }
        if snapshot.basis.incomplete {
            warnings.push("Balances are blank because the account history is incomplete.".into());
        }
        if snapshot.basis.lagging {
            warnings.push(
                "Balances are unavailable until the ledger catches up with synced transactions."
                    .into(),
            );
        }
        if snapshot.basis.unavailable {
            warnings.push("Balances are unavailable because stored balances are missing.".into());
        }
        let mut counts = BalanceCounts::default();
        let mut pending_rows = 0;
        let mut date_order_blank_balances = 0;
        let mut partial_address_rows = 0;
        let mut fallback_time_rows = 0;
        for entry in &snapshot.selected {
            partial_address_rows +=
                usize::from(entry.details.address_detail == AddressDetail::Partial);
            if snapshot.rows[entry.position.index].status == Status::Pending {
                pending_rows += 1;
                continue;
            }
            fallback_time_rows += usize::from(entry.fallback_time);
            if entry.position.balance.is_some() {
                counts.final_count += 1;
            } else {
                counts.unknown += 1;
                date_order_blank_balances += usize::from(entry.position.date_order_blank);
            }
        }
        if date_order_blank_balances > 0 {
            let noun = if date_order_blank_balances == 1 {
                "balance"
            } else {
                "balances"
            };
            warnings.push(format!(
                "{date_order_blank_balances} {noun} left blank because block times cross midnight out of order."
            ));
        }
        if partial_address_rows > 0 {
            warnings.push(format!(
                "{partial_address_rows} {} partial address details.",
                if partial_address_rows == 1 {
                    "transaction has"
                } else {
                    "transactions have"
                }
            ));
        }
        if fallback_time_rows > 0 {
            let verb = if fallback_time_rows == 1 {
                "transaction uses"
            } else {
                "transactions use"
            };
            warnings.push(format!(
                "{fallback_time_rows} {verb} saved ledger times because block times were missing or inconsistent. Check the accounting dates."
            ));
        }
        TransactionSummary {
            account_id: request.account_id,
            from: request.from.clone(),
            to: request.to.clone(),
            timezone,
            plaintext: true,
            include_pending: request.include_pending,
            rows: snapshot.selected.len(),
            pending_rows,
            history_coverage,
            balance_reliability: counts,
            date_order_blank_balances,
            partial_address_rows,
            fallback_time_rows,
            warnings,
        }
    }

    pub(crate) fn build_statement(
        user: UserId,
        request: TransactionExportRequest,
        now: Timestamp,
        limit: usize,
    ) -> Result<TransactionDownload, ApiErrorEnvelope> {
        let unsupported = || validation("Select a Bitcoin account to export transactions.");
        let account_id = request.account_id;
        let internal = |reason| failure(user, account_id, reason, None);
        let range = request.period()?;
        match db::resolve_wallet_account_record_kind(user, account_id)
            .map_err(|_| internal("account lookup failed"))?
        {
            None => return Err(ApiErrorEnvelope::not_found("Account not found")),
            Some(WalletAccountRecordKind::Manual) => return Err(unsupported()),
            Some(WalletAccountRecordKind::Native) => {}
        }
        let native: DigitalAssetAccountId = account_id
            .to_string()
            .parse()
            .map_err(|_| internal("account ID conversion failed"))?;
        let settings = db::load_settings(user).map_err(|_| internal("settings lookup failed"))?;
        let timezone = settings.timezone.unwrap_or(UserTimezone::UTC);
        let selection = Selection {
            range,
            timezone,
            include_pending: request.include_pending,
        };
        let entitlements = crate::payments::entitlements::load_feature_entitlements(user, now)
            .map_err(|_| internal("entitlement lookup failed"))?;
        let cap =
            TransactionCount::from_u32(entitlements.historical_backfill_transactions_per_account);
        let snapshot =
            db::load_statement_snapshot(user, native, selection, cap, limit).map_err(|err| {
                match err {
                    db::StatementLoadError::TooLarge => too_large(),
                    db::StatementLoadError::Invalid(reason) => internal(reason),
                    db::StatementLoadError::Database(err) => match err.to_string().as_str() {
                        "Expected a Bitcoin account" => unsupported(),
                        "Account not found" => ApiErrorEnvelope::not_found("Account not found"),
                        _ => internal("statement snapshot read failed"),
                    },
                }
            })?;
        let timestamps = snapshot
            .selected
            .iter()
            .filter(|entry| snapshot.rows[entry.position.index].status == Status::Confirmed)
            .map(|entry| entry.position.timestamp.timestamp())
            .collect::<Vec<_>>();
        let prices = resolve_transaction_prices(
            user,
            SyncedAssetId::Bitcoin,
            snapshot.network,
            &timestamps,
            &settings,
        )
        .map_err(|_| internal("price lookup failed"))?;
        let summary = summary(&request, timezone, &snapshot);
        let file_name = file_name(
            account_id,
            snapshot.account_label.as_deref(),
            selection,
            now,
        );
        let csv =
            render_csv(account_id, snapshot, prices.as_ref(), limit).map_err(|err| match err {
                CsvError::TooLarge => too_large(),
                _ => internal("CSV rendering failed"),
            })?;
        let download = TransactionDownload {
            file_name,
            csv,
            summary,
        };
        check_encoded_size(user, &download, limit)?;
        Ok(download)
    }

    fn render_csv(
        account_id: WalletAccountId,
        snapshot: StatementSnapshot,
        prices: Option<&TransactionPrices>,
        limit: usize,
    ) -> Result<String, CsvError> {
        let mut rows = Vec::with_capacity(snapshot.selected.len());
        for entry in snapshot.selected {
            let position = entry.position;
            let row = &snapshot.rows[position.index];
            let movement = entry.movement;
            let (status, fiat) = match row.status {
                Status::Pending => (StatementStatus::Pending, None),
                Status::Confirmed => {
                    let status = StatementStatus::Confirmed {
                        block_height: row
                            .block_height
                            .map(u64::try_from)
                            .transpose()
                            .map_err(|_| CsvError::InvalidData)?,
                        block_hash: entry.block_hash,
                        balance: position.balance,
                    };
                    let fiat = prices
                        .and_then(|prices| {
                            prices
                                .quote_at(position.timestamp.timestamp())
                                .map(|quote| price_movement(&movement, quote, prices.currency))
                        })
                        .transpose()?;
                    (status, fiat)
                }
                _ => return Err(CsvError::InvalidData),
            };
            rows.push(StatementRow {
                timestamp: position.timestamp,
                txid: row.txid.clone(),
                status,
                direction: row.direction,
                network: snapshot.network,
                account_id,
                account_label: snapshot.account_label.clone(),
                wallet_label: snapshot.wallet_label.clone(),
                amount: movement.amount,
                amount_excluding_fee: movement.amount_excluding_fee,
                fee: movement.fee,
                network_fee: movement.network_fee,
                owned_input_total: movement.owned_input_total,
                owned_output_total: movement.owned_output_total,
                fiat_currency: prices.map(|p| p.currency),
                fiat,
                address_detail: entry.details.address_detail,
                inputs: entry.details.inputs,
                outputs: entry.details.outputs,
            });
        }
        write_csv(rows, limit)
    }

    #[cfg(all(test, feature = "server", not(bitgarth_db_unit_only)))]
    mod tests {
        use super::*;
        use crate::amounts::UnsignedAmount;
        use crate::backend::transaction_values::ResolvedQuote;
        use crate::db::{BitcoinAccountHistoryCoverage as Coverage, StatementEntry};
        use crate::exports::transaction_csv::{
            BalanceBasis, CanonicalFacts, PublishedRow, SelectedRow, resolve_details,
        };
        use crate::transactions::{
            AccountTransactionDirection, ChainTipHeight, PriceSource, TxHash,
        };
        use crate::wallets::Network;
        use serde_json::json;

        fn request() -> TransactionExportRequest {
            serde_json::from_value(json!({"account_id":"01JGFJJZ00DQJQJWQGJ8NDZSM6"})).unwrap()
        }

        fn payment(amount: i128) -> Movement {
            Movement {
                amount,
                amount_excluding_fee: Some(amount + 500),
                fee: Some(UnsignedAmount::from_u128(500)),
                network_fee: None,
                owned_input_total: None,
                owned_output_total: None,
                lagging: false,
            }
        }

        #[test]
        fn statement_rounds_exact_product_once() {
            let eur = CurrencyCode::from_code("EUR").unwrap();
            for (sats, rate, cents) in [
                (10, "49999.9999999999999999999999", 0),
                (10, "50000", 1),
                // The unscaled product is wider than u128 and just below a half cent.
                (
                    123_456_789_010,
                    "49999.999999999999999999999999",
                    6_172_839_450,
                ),
                (
                    123_456_789_010,
                    "50000.000000000000000000000001",
                    6_172_839_451,
                ),
            ] {
                let quote = ResolvedQuote {
                    rate: rate.parse().unwrap(),
                    source: PriceSource::User,
                };
                for sign in [1, -1] {
                    let movement = payment(sats * i128::from(sign));
                    let fiat = price_movement(&movement, quote, eur).unwrap();
                    assert_eq!(
                        fiat.amount,
                        Decimal::new(cents * sign, 2),
                        "{sats} at {rate}"
                    );
                }
            }
        }

        #[test]
        fn statement_price_sources() {
            let eur = CurrencyCode::from_code("EUR").unwrap();
            for (rate, source, sats, expected) in [
                (84000, PriceSource::User, -100500, [-8442, -8400, 42]),
                (85000, PriceSource::CoinGeckoDaily, -500, [-43, 0, 43]),
                (0, PriceSource::User, -500, [0, 0, 0]),
            ] {
                let quote = ResolvedQuote {
                    rate: Decimal::from(rate),
                    source,
                };
                let fiat = price_movement(&payment(sats), quote, eur).unwrap();
                assert_eq!(fiat.source, source);
                assert_eq!(
                    [
                        fiat.amount,
                        fiat.amount_excluding_fee.unwrap(),
                        fiat.fee.unwrap()
                    ],
                    expected.map(|n| Decimal::new(n, 2))
                );
            }
            let shared = Movement {
                fee: None,
                amount_excluding_fee: None,
                ..payment(-50000)
            };
            let quote = ResolvedQuote {
                rate: Decimal::from(88000),
                source: PriceSource::CoinGeckoDaily,
            };
            let fiat = price_movement(&shared, quote, eur).unwrap();
            assert_eq!(
                (fiat.amount, fiat.amount_excluding_fee, fiat.fee),
                (Decimal::from(-44), None, None)
            );
            let maximum = ResolvedQuote {
                rate: Decimal::MAX,
                ..quote
            };
            let one_btc = Movement {
                amount: 100_000_000,
                ..shared
            };
            assert_eq!(
                price_movement(&one_btc, maximum, eur).unwrap().amount,
                Decimal::MAX
            );
            assert!(price_movement(&payment(-200_000_000), maximum, eur).is_err());
        }

        #[test]
        fn statement_filenames() {
            let mut req = request();
            assert!(!req.include_pending);
            let zone = "Europe/Amsterdam".parse().unwrap();
            let now = "2026-11-19T23:30:00Z".parse().unwrap();
            let name = |req: &TransactionExportRequest, label: Option<&str>| {
                file_name(
                    req.account_id,
                    label,
                    Selection {
                        range: req.period().unwrap(),
                        timezone: zone,
                        include_pending: false,
                    },
                    now,
                )
            };
            assert_eq!(
                name(&req, Some("  /My__Savings?? ")),
                "my-savings-bitcoin-2026-11-20.csv"
            );
            assert_eq!(
                name(&req, Some("貯金")),
                format!("account-{}-bitcoin-2026-11-20.csv", req.account_id)
            );
            assert_eq!(
                name(&req, Some(&"A".repeat(90))),
                format!("{}-bitcoin-2026-11-20.csv", "a".repeat(64))
            );
            req.from = Some("2024-01-01".into());
            assert!(
                build_statement(UserId::new(), req.clone(), now, 1000)
                    .unwrap_err()
                    .is_validation()
            );
            req.to = Some("2024-12-31".into());
            assert_eq!(name(&req, Some("Savings")), "savings-bitcoin-2024.csv");
            req.from = Some("2023-04-06".into());
            assert_eq!(
                name(&req, Some("Savings")),
                "savings-bitcoin-2023-04-06_2024-12-31.csv"
            );
            for bad in [
                "2024-1-01",
                "2024-01-01T00:00:00",
                "2023-02-29",
                "2025-01-01",
                " 2024-01-01",
            ] {
                req.from = Some(bad.into());
                assert!(req.period().is_err(), "{bad}");
            }
        }

        #[test]
        fn encoded_statement_limit() {
            let snapshot = StatementSnapshot {
                rows: vec![],
                selected: vec![],
                account_label: None,
                wallet_label: None,
                coverage: Coverage::Unscanned,
                syncing: false,
                network: Network::Mainnet,
                basis: BalanceBasis::PROVEN,
            };
            let download = TransactionDownload {
                file_name: "savings-bitcoin-2026.csv".into(),
                csv: format!("\"Savings €{}\"\r\n", "\"\"".repeat(100)),
                summary: summary(&request(), UserTimezone::UTC, &snapshot),
            };
            let bytes = serde_json::to_vec(&download).unwrap().len();
            let user = UserId::new();
            check_encoded_size(user, &download, bytes).unwrap();
            for limit in [bytes - 1, bytes - 100, download.csv.len() - 1] {
                let error = check_encoded_size(user, &download, limit).unwrap_err();
                assert!(error.is_validation());
                assert_eq!(error.message, "Export too large. Choose a shorter period.");
            }
        }

        #[test]
        fn statement_summary_counts() {
            let mut req = request();
            req.include_pending = true;
            let mut snapshot = StatementSnapshot {
                rows: vec![],
                selected: vec![],
                account_label: None,
                wallet_label: None,
                coverage: Coverage::Limited,
                syncing: true,
                network: Network::Mainnet,
                basis: BalanceBasis {
                    incomplete: true,
                    ..BalanceBasis::PROVEN
                },
            };
            let get = |snapshot: &StatementSnapshot| summary(&req, UserTimezone::UTC, snapshot);
            let empty = get(&snapshot);
            assert_eq!(
                serde_json::to_value(&empty).unwrap(),
                json!({
                    "account_id":req.account_id, "from":null, "to":null, "timezone":"UTC",
                    "plaintext":true, "include_pending":true, "rows":0, "pending_rows":0,
                    "history_coverage":"limited", "balance_reliability":{"final":0,"unknown":0},
                    "date_order_blank_balances":0,"partial_address_rows":0,"fallback_time_rows":0,
                    "warnings":empty.warnings,
                })
            );
            assert!(empty.warnings.iter().any(|w| w.contains("history limit")));
            assert!(empty.warnings.iter().any(|w| w.contains("syncing")));
            snapshot.syncing = false;
            assert!(!get(&snapshot).warnings.join(" ").contains("syncing"));
            snapshot.coverage = Coverage::Unscanned;
            assert!(get(&snapshot).warnings.join(" ").contains("scanned"));
            snapshot.coverage = Coverage::Complete {
                coverage_height: ChainTipHeight::try_new(100).unwrap(),
            };
            snapshot.basis = BalanceBasis::PROVEN;
            assert!(get(&snapshot).warnings.is_empty());
            for (index, status) in [Status::Confirmed, Status::Confirmed, Status::Pending]
                .into_iter()
                .enumerate()
            {
                let row = PublishedRow {
                    txid: TxHash::parse(&format!("{index:064x}")).unwrap(),
                    block_height: None,
                    occurred_at: Timestamp::UNIX_EPOCH,
                    first_seen_at: Timestamp::UNIX_EPOCH,
                    balance_delta: -500,
                    closing_balance: None,
                    status,
                    direction: AccountTransactionDirection::Outgoing,
                    from_addresses: vec![],
                    to_addresses: vec![],
                };
                let mut details = resolve_details(&row, &CanonicalFacts::default(), &[]);
                if index != 2 {
                    details.address_detail = AddressDetail::Complete;
                }
                snapshot.selected.push(StatementEntry {
                    position: SelectedRow {
                        index,
                        timestamp: row.occurred_at.to_zoned(UserTimezone::UTC.zone()),
                        balance: (index == 0).then(UnsignedAmount::zero),
                        date_order_blank: index == 1,
                    },
                    movement: payment(-500),
                    details,
                    block_hash: None,
                    fallback_time: index == 1,
                });
                snapshot.rows.push(row);
            }
            let result = get(&snapshot);
            assert_eq!(
                (
                    result.rows,
                    result.pending_rows,
                    result.balance_reliability.final_count,
                    result.balance_reliability.unknown
                ),
                (3, 1, 1, 1)
            );
            assert_eq!(
                (
                    result.date_order_blank_balances,
                    result.partial_address_rows,
                    result.fallback_time_rows
                ),
                (1, 1, 1)
            );
            let warnings = result.warnings.join(" ");
            for reason in ["midnight", "address", "ledger"] {
                assert!(warnings.contains(reason), "{warnings}");
            }
            snapshot.selected[1].position.date_order_blank = false;
            snapshot.basis.unavailable = true;
            let warnings = get(&snapshot).warnings.join(" ");
            assert!(
                warnings.contains("stored")
                    && !warnings.contains("syncing")
                    && !warnings.contains("midnight")
            );
            snapshot.network = Network::Signet;
            let prices = resolve_transaction_prices(
                UserId::new(),
                SyncedAssetId::Bitcoin,
                snapshot.network,
                &[Timestamp::UNIX_EPOCH],
                &Default::default(),
            )
            .unwrap();
            let csv = render_csv(req.account_id, snapshot, prices.as_ref(), 100_000).unwrap();
            for record in csv.lines().skip(1) {
                assert_eq!(
                    record.split(',').skip(22).take(6).collect::<Vec<_>>(),
                    [""; 6]
                );
            }
        }
    }

    #[cfg(all(test, feature = "db-tests"))]
    mod db_tests {
        use super::*;
        use crate::db::{self, DailyPricePointUpsert};
        use crate::services::price_overrides::NewPriceOverride;
        use crate::transactions::{SyncIntegrationId, TrackedAddress, TxHash};
        use crate::wallets::Network;

        #[test]
        fn statement_refresh_diff() {
            let _runtime = db::acquire_test_runtime().unwrap();
            let user = UserId::new();
            db::setup_test_user(user);
            let (account, _, first, now) =
                db::seed_btc_partial_backfill_fixture_with_balance(user, 50_000);
            let sql = |sql: &str| {
                db::with_user_db_mut(user, |conn| {
                    conn.execute_batch(sql)
                        .map_err(|e| db::DbError::new(e.to_string()))
                })
                .unwrap()
            };
            sql("UPDATE transaction_sync_state SET mempool_history_complete_tx_count=1, mempool_history_complete_height=777;
             UPDATE chain_transactions SET block_hash=lower(hex(zeroblob(32)))");
            db::refresh_account_integration_sync_state(
                user,
                account,
                SyncIntegrationId::Mempool,
                now,
            )
            .unwrap();
            let eur = CurrencyCode::from_code("EUR").unwrap();
            db::save_currency(user, eur).unwrap();
            let req = TransactionExportRequest {
                account_id: account.to_string().parse().unwrap(),
                from: None,
                to: None,
                include_pending: false,
            };
            let get = || build_statement(user, req.clone(), now, 100_000).unwrap();
            let first_download = get();
            assert_eq!(
                first_download.summary.history_coverage,
                HistoryCoverage::Complete
            );
            assert!(
                first_download
                    .csv
                    .contains("Received Bitcoin,0.00050000,BTC,0.00050000")
            );
            sql("UPDATE transaction_sync_state SET last_tip_height=778");
            assert_eq!(get().csv, first_download.csv);
            let second = "2026-01-11T12:00:00Z".parse().unwrap();
            db::reconcile_address_transactions(
                user,
                SyncedAssetId::Bitcoin,
                Network::Mainnet,
                &[db::SyncTransactionRecord {
                    tx_hash: TxHash::parse(&"b".repeat(64)).unwrap(),
                    status: Status::Confirmed,
                    block_height: Some(101),
                    block_time: Some(second),
                    block_hash: None,
                    fee_amount: None,
                    inputs: vec![],
                    outputs: vec![db::SyncTransactionOutputRecord {
                        output_index: 0,
                        raw_address: Some(
                            TrackedAddress::parse("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4")
                                .unwrap(),
                        ),
                        script_pubkey_hex: "0014deadbeef".to_owned(),
                        value_amount: 50_000,
                    }],
                }],
                second,
            )
            .unwrap();
            sql(
                "UPDATE transaction_sync_state SET mempool_history_complete_tx_count=2,mempool_history_complete_height=778",
            );
            db::rebuild_account_transaction_ledger(user, account, now).unwrap();
            let two = get().csv;
            assert!(two.starts_with(&first_download.csv));
            assert_eq!(two.lines().count(), 3);
            sql("UPDATE digital_asset_accounts SET label='Savings',label_key='savings'");
            let named = get().csv;
            assert_eq!(named, two.replace(",Bitcoin Account 1,", ",Savings,"));
            sql("UPDATE wallets SET label='Cold',label_key='cold'");
            let renamed = get().csv;
            assert_eq!(renamed.replace(",Cold,", ",BTC Partial Backfill,"), named);

            let conn = db::initialize_prices_db().unwrap();
            db::upsert_daily_price_points(
                &conn,
                &[DailyPricePointUpsert {
                    asset_id: "bitcoin".into(),
                    quote_currency: eur,
                    price_time_utc: first,
                    date_utc: UserTimezone::UTC.local_date(first),
                    price: Decimal::from(80000),
                    provider_asset_id: "bitcoin".into(),
                    provider_quote_id: Some("eur".into()),
                    license_scope: "public_keyless".into(),
                    retrieved_at: now,
                }],
            )
            .unwrap();
            assert_eq!(get().csv, renamed);
            db::set_price_fetching_enabled(user, true).unwrap();
            let provider = get().csv;
            assert!(provider.contains("EUR,80000,coingecko_daily,40.00,40.00,0.00"));
            assert_eq!(provider.lines().last(), renamed.lines().last());
            db::upsert_current_price_cache(
                &conn,
                db::CurrentPriceCacheUpsert {
                    asset_id: "bitcoin".into(),
                    quote_currency: eur,
                    provider: "coingecko".into(),
                    provider_asset_id: "bitcoin".into(),
                    provider_quote_id: Some("eur".into()),
                    price: Decimal::from(90000),
                    observed_at: Some(now),
                    retrieved_at: now,
                    license_scope: "public_keyless".into(),
                },
            )
            .unwrap();
            assert_eq!(get().csv, provider);
            let save = |time, rate: i64| {
                db::upsert_price_override(
                    user,
                    NewPriceOverride {
                        subject: crate::backend::prices::native_asset_price_subject(
                            SyncedAssetId::Bitcoin,
                        ),
                        quote_currency: eur,
                        price_time_utc: time,
                        price: Decimal::from(rate),
                        source_note: Some("private-note".into()),
                    },
                    now,
                )
                .unwrap()
            };
            save("2026-01-10T12:00:01Z".parse().unwrap(), 1);
            assert_eq!(get().csv, provider);
            save(first, 84000);
            let corrected = get().csv;
            assert_eq!(
                corrected,
                provider.replace(
                    "80000,coingecko_daily,40.00,40.00",
                    "84000,user,42.00,42.00"
                )
            );
            save(first, 0);
            assert!(get().csv.contains("EUR,0,user,0.00,0.00,0.00"));
            sql("UPDATE account_transaction_ledger SET status='pending',block_height=NULL");
            let pending = build_statement(
                user,
                TransactionExportRequest {
                    include_pending: true,
                    ..req.clone()
                },
                now,
                100_000,
            )
            .unwrap();
            assert_eq!(
                (
                    pending.summary.pending_rows,
                    pending.summary.fallback_time_rows
                ),
                (2, 0)
            );
            assert_eq!(pending.csv.matches("EUR,,,,,,partial").count(), 2);
            assert_eq!(get().summary.rows, 0);
            let other = UserId::new();
            db::setup_test_user(other);
            let missing = build_statement(other, req, now, 100_000).unwrap_err();
            assert_eq!(missing, ApiErrorEnvelope::not_found("Account not found"));
        }
    }
}
