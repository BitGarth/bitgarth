use std::io::Write;

use jiff::civil::Date;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::files::{Policy, destination};
use super::{find_account, load_wallets};
use crate::args::{TransactionFormat, TransactionsArgs};
use crate::context::{CliError, Context, decode};
use crate::model::Account;
use crate::ui;

const HEADER: &str = concat!(
    "date,description,amount,currency,balance,txid,amount_excluding_fee,fee,network_fee,",
    "transaction_status,direction,timestamp,block_height,block_hash,network,account_id,",
    "account_label,wallet_label,label,category,owned_input_total,owned_output_total,",
    "fiat_currency,fiat_rate,fiat_source,fiat_amount,fiat_amount_excluding_fee,fiat_fee,",
    "address_detail,input_addresses,output_addresses,inputs_json,outputs_json\r\n"
);

#[derive(Serialize, Deserialize, PartialEq)]
struct Selection {
    account_id: String,
    #[serde(deserialize_with = "Option::deserialize")]
    from: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    to: Option<String>,
    include_pending: bool,
}

#[derive(Deserialize)]
struct Download {
    file_name: String,
    csv: String,
    summary: Summary,
}

#[derive(Serialize, Deserialize)]
struct Summary {
    #[serde(flatten)]
    selection: Selection,
    timezone: String,
    plaintext: bool,
    rows: usize,
    pending_rows: usize,
    history_coverage: String,
    balance_reliability: Balances,
    date_order_blank_balances: usize,
    partial_address_rows: usize,
    fallback_time_rows: usize,
    warnings: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Balances {
    #[serde(rename = "final")]
    final_count: usize,
    unknown: usize,
}

fn valid_date(text: &str) -> bool {
    text.len() == 10
        && text
            .parse::<Date>()
            .is_ok_and(|date| text == date.to_string())
}

fn period(args: &TransactionsArgs) -> Result<(Option<String>, Option<String>), CliError> {
    let invalid = || {
        CliError::Usage(
            "Use --year YYYY or valid YYYY-MM-DD dates with --from on or before --to.".into(),
        )
    };
    match (&args.year, &args.from, &args.to) {
        (None, None, None) => Ok((None, None)),
        (Some(text), None, None) if text.len() == 4 && text.bytes().all(|b| b.is_ascii_digit()) => {
            let year = text.parse::<i16>().map_err(|_| invalid())?;
            let first = Date::new(year, 1, 1).map_err(|_| invalid())?;
            let last = Date::new(year, 12, 31).map_err(|_| invalid())?;
            Ok((Some(first.to_string()), Some(last.to_string())))
        }
        (None, Some(from), Some(to)) if valid_date(from) && valid_date(to) && from <= to => {
            Ok((Some(from.clone()), Some(to.clone())))
        }
        _ => Err(invalid()),
    }
}

impl Selection {
    fn period_suffix(&self) -> Option<String> {
        let (from, to) = (self.from.as_ref()?, self.to.as_ref()?);
        if let Some(year) = from.strip_suffix("-01-01")
            && to.strip_suffix("-12-31") == Some(year)
        {
            Some(year.to_owned())
        } else {
            Some(format!("{from}_{to}"))
        }
    }

    fn accepts_name(&self, name: &str) -> bool {
        let Some((slug, suffix)) = name
            .strip_suffix(".csv")
            .and_then(|stem| stem.rsplit_once("-bitcoin-"))
        else {
            return false;
        };
        let fallback = slug.strip_prefix("account-").is_some_and(|id| {
            id == self.account_id && id.len() == 26 && id.bytes().all(|c| c.is_ascii_alphanumeric())
        });
        let normal = slug.len() <= 64
            && slug.split('-').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            });
        (normal || fallback)
            && self
                .period_suffix()
                .map_or_else(|| valid_date(suffix), |period| suffix == period)
    }
}

// Only labels and position arrays are quoted by the v1 writer. Borrow the
// original fields so even large JSON arrays need no second buffer.
fn take_record<'a>(input: &mut &'a str) -> Option<[&'a str; 33]> {
    let mut fields = [""; 33];
    for (index, field) in fields.iter_mut().enumerate() {
        let start = *input;
        if let Some(mut quoted) = start.strip_prefix('"') {
            if !matches!(index, 16 | 17 | 31 | 32) {
                return None;
            }
            loop {
                let (_, after) = quoted.split_once('"')?;
                let Some(rest) = after.strip_prefix('"') else {
                    *input = after;
                    break;
                };
                quoted = rest;
            }
        } else {
            *input = &start[start.find([',', '"', '\r', '\n'])?..];
        }
        *field = &start[..start.len() - input.len()];
        *input = input.strip_prefix(if index == 32 { "\r\n" } else { "," })?;
    }
    Some(fields)
}

impl Download {
    fn validate(&self, request: &Selection) -> Result<(), CliError> {
        let summary = &self.summary;
        let balances = &summary.balance_reliability;
        let invalid =
            || CliError::Failed("The server returned an invalid transaction export.".into());
        let confirmed = summary
            .rows
            .checked_sub(summary.pending_rows)
            .ok_or_else(invalid)?;
        let mut body = self.csv.strip_prefix(HEADER).ok_or_else(invalid)?;
        if summary.selection != *request
            || !summary.plaintext
            || summary.timezone.trim().is_empty()
            || summary.timezone.chars().any(char::is_control)
            || !matches!(
                summary.history_coverage.as_str(),
                "complete" | "limited" | "syncing" | "unscanned"
            )
            || (!request.include_pending && summary.pending_rows != 0)
            || balances.final_count.checked_add(balances.unknown) != Some(confirmed)
            || summary.fallback_time_rows > confirmed
            || summary.date_order_blank_balances > balances.unknown
        {
            return Err(invalid());
        }
        let mut final_balances = 0;
        let mut partial = 0;
        for index in 0..summary.rows {
            let row = take_record(&mut body).ok_or_else(invalid)?;
            let pending = index >= confirmed;
            if !valid_date(row[0])
                || request.from.as_deref().is_some_and(|from| row[0] < from)
                || request.to.as_deref().is_some_and(|to| row[0] > to)
                || row[3] != "BTC"
                || row[9] != if pending { "pending" } else { "confirmed" }
                || (pending && (!row[4].is_empty() || !row[12].is_empty() || !row[13].is_empty()))
                || !matches!(row[10], "send" | "receive" | "self_transfer")
                || !row[11].starts_with(row[0])
                || row[15] != request.account_id
                || !row[18].is_empty()
                || !row[19].is_empty()
                || !matches!(row[28], "complete" | "partial")
            {
                return Err(invalid());
            }
            final_balances += usize::from(!row[4].is_empty());
            partial += usize::from(row[28] == "partial");
        }
        if !body.is_empty()
            || final_balances != balances.final_count
            || partial != summary.partial_address_rows
        {
            return Err(invalid());
        }
        Ok(())
    }
}

pub(super) fn run(context: &Context, args: TransactionsArgs) -> Result<(), CliError> {
    match args.format {
        TransactionFormat::Csv => export_csv(context, args),
    }
}

fn export_csv(context: &Context, args: TransactionsArgs) -> Result<(), CliError> {
    if args.account.trim().is_empty() {
        return Err(CliError::Usage(
            "Choose an account from `bitgarth account list`.".into(),
        ));
    }
    let (from, to) = period(&args)?;
    let session = context.session()?;
    let (_, wallets) = load_wallets(&session)?;
    let (_, account) = find_account(&wallets, &args.account)?;
    if !matches!(account, Account::Native(native) if native.asset == "bitcoin") {
        return Err(CliError::Usage(
            "Choose an on-chain Bitcoin account from `bitgarth account list`.".into(),
        ));
    }
    let request = Selection {
        account_id: account.id().to_owned(),
        from,
        to,
        include_pending: args.include_pending,
    };
    ui::warn(
        "This CSV is unencrypted and contains private financial data. The suggested filename can reveal the account label.",
    );
    let raw = session.send(Method::POST, &["exports", "transactions"], &json!(request))?;
    let download: Download = decode(raw).map_err(|_| {
        CliError::Failed("The server returned an invalid transaction export.".into())
    })?;
    download.validate(&request)?;
    let output = destination(
        args.output.as_deref(),
        || {
            if !request.accepts_name(&download.file_name) {
                return Err(CliError::Failed(
                    "The server suggested an invalid CSV filename.".into(),
                ));
            }
            Ok(download.file_name)
        },
        Policy::Csv {
            overwrite: args.overwrite,
        },
    )?;
    output.save(|staged| staged.write_all(download.csv.as_bytes()))?;
    let file = &output.file;

    let summary = &download.summary;
    let period = request.period_suffix().map_or_else(
        || "all history".to_owned(),
        |range| range.replace('_', " to "),
    );
    ui::success(&format!(
        "Saved {} · {} {} · {period} · {}",
        file.display(),
        summary.rows,
        if summary.rows == 1 {
            "transaction"
        } else {
            "transactions"
        },
        summary.timezone
    ));
    ui::info(&format!(
        "History {} at last sync. {} final balances, {} unknown. {} pending.",
        summary.history_coverage,
        summary.balance_reliability.final_count,
        summary.balance_reliability.unknown,
        summary.pending_rows
    ));
    for warning in &summary.warnings {
        ui::warn(warning);
    }
    if context.json() {
        let mut feedback = json!(summary);
        feedback["file"] = json!(file.to_string_lossy());
        context.print_json(&feedback)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_matching_basename_can_select_a_file() {
        let mut request = Selection {
            account_id: "01JC2XBBBBBBBBBBBBBBBBBBBB".into(),
            from: None,
            to: None,
            include_pending: false,
        };
        let good = "cold-2-bitcoin-2026-03-01.csv";
        assert!(request.accepts_name(good));
        for name in [
            ".",
            "..",
            "/cold-bitcoin-2026-03-01.csv",
            "../cold-bitcoin-2026-03-01.csv",
            "sub/cold-bitcoin-2026-03-01.csv",
            r"sub\cold-bitcoin-2026-03-01.csv",
            "C:cold-bitcoin-2026-03-01.csv",
            "cold-bitcoin-2026-02-29.csv",
            "cold-bitcoin-2026.csv",
            "cold--1-bitcoin-2026-03-01.csv",
            "cold-bitcoin-2026-03-01.csv.bak",
            "account-01JC2XAAAAAAAAAAAAAAAAAAAA-bitcoin-2026-03-01.csv",
            &format!("{}-bitcoin-2026-03-01.csv", "x".repeat(65)),
        ] {
            assert!(!request.accepts_name(name), "{name}");
        }
        request.from = Some("2025-04-06".into());
        request.to = Some("2026-04-05".into());
        assert!(request.accepts_name("cold-bitcoin-2025-04-06_2026-04-05.csv"));
        assert!(!request.accepts_name("cold-bitcoin-2025-04-06_2026-04-06.csv"));
    }
}
