use super::*;
use crate::amounts::format_unsigned_amount_fixed;
use crate::backend::TRANSACTION_CSV_HEADER;
use serde::{Serialize, Serializer};

pub(crate) fn write_csv(
    rows: impl IntoIterator<Item = StatementRow>,
    limit: usize,
) -> Result<String, CsvError> {
    let mut csv = Csv {
        body: String::new(),
        limit,
    };
    csv.push(TRANSACTION_CSV_HEADER)?;
    for row in rows {
        csv.record(row)?;
    }
    Ok(csv.body)
}

fn btc(value: UnsignedAmount) -> String {
    format_unsigned_amount_fixed(value, 8)
}

fn signed(value: i128) -> Result<String, CsvError> {
    let magnitude = value.checked_abs().ok_or(CsvError::Arithmetic)?;
    let mut text = btc(UnsignedAmount::from_u128(magnitude as u128));
    if value < 0 {
        text.insert(0, '-');
    }
    Ok(text)
}

pub(super) fn serialize_value<S: Serializer>(
    value: &Option<UnsignedAmount>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    value.map(btc).serialize(serializer)
}

fn timestamp(local: &jiff::Zoned) -> String {
    let pattern = match local.timestamp().subsec_nanosecond() {
        0 => "%FT%T%:z",
        n if n % 1_000_000 == 0 => "%FT%T%.3f%:z",
        n if n % 1_000 == 0 => "%FT%T%.6f%:z",
        _ => "%FT%T%.9f%:z",
    };
    local.strftime(pattern).to_string()
}

struct Csv {
    body: String,
    limit: usize,
}

impl Csv {
    fn push(&mut self, text: &str) -> Result<(), CsvError> {
        if text.len() > self.limit - self.body.len() {
            return Err(CsvError::TooLarge);
        }
        self.body.push_str(text);
        Ok(())
    }

    fn escaped(&mut self, text: &str) -> Result<(), CsvError> {
        for part in text.split_inclusive('"') {
            self.push(part)?;
            if part.ends_with('"') {
                self.push("\"")?;
            }
        }
        Ok(())
    }

    fn label(&mut self, label: Option<&str>) -> Result<(), CsvError> {
        let text = label.unwrap_or_default();
        let quoted = text.contains([',', '"', '\r', '\n']);
        if quoted {
            self.push("\"")?;
        }
        let trimmed = text.trim_start_matches(|c: char| c.is_whitespace() || c.is_control());
        if text.starts_with(['\t', '\r', '\n'])
            || trimmed.starts_with(['=', '+', '-', '@', '＝', '＋', '－', '＠'])
        {
            self.push("'")?;
        }
        self.escaped(text)?;
        if quoted {
            self.push("\"")?;
        }
        self.push(",")
    }

    fn addresses<'a>(&mut self, addresses: impl Iterator<Item = &'a str>) -> Result<(), CsvError> {
        for (i, address) in addresses.enumerate() {
            if address.is_empty() || !address.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return Err(CsvError::InvalidData);
            }
            if i != 0 {
                self.push(" ")?;
            }
            self.push(address)?;
        }
        self.push(",")
    }

    // Encode one position at a time so a large transaction cannot build an
    // unbounded JSON array before the CSV byte limit is checked.
    fn positions(&mut self, entries: &[impl Serialize]) -> Result<(), CsvError> {
        if entries.is_empty() {
            return self.push("[]");
        }
        self.push("\"[")?;
        for (i, entry) in entries.iter().enumerate() {
            if i != 0 {
                self.push(",")?;
            }
            let json = serde_json::to_string(entry).map_err(|_| CsvError::Encoding)?;
            self.escaped(&json)?;
        }
        self.push("]\"")
    }

    fn record(&mut self, row: StatementRow) -> Result<(), CsvError> {
        let (status, height, hash, balance) = match row.status {
            StatementStatus::Confirmed {
                block_height,
                block_hash,
                balance,
            } => ("confirmed", block_height, block_hash, balance),
            StatementStatus::Pending => ("pending", None, None, None),
        };
        let (direction, description) = match row.direction {
            AccountTransactionDirection::Incoming => ("receive", "Received Bitcoin"),
            AccountTransactionDirection::Outgoing => ("send", "Sent Bitcoin"),
            AccountTransactionDirection::SelfTransfer => ("self_transfer", "Self-transfer Bitcoin"),
        };
        let native = |value: Option<UnsignedAmount>| value.map(btc).unwrap_or_default();
        for cell in [
            &row.timestamp.date().to_string(),
            description,
            &signed(row.amount)?,
            "BTC",
            &native(balance),
            row.txid.as_str(),
            &row.amount_excluding_fee
                .map(signed)
                .transpose()?
                .unwrap_or_default(),
            &native(row.fee),
            &native(row.network_fee),
            status,
            direction,
            &timestamp(&row.timestamp),
            &height.map(|h| h.to_string()).unwrap_or_default(),
            &hash.map(|h| h.to_string()).unwrap_or_default(),
            row.network.as_str(),
            &row.account_id.to_string(),
        ] {
            self.push(cell)?;
            self.push(",")?;
        }
        self.label(row.account_label.as_deref())?;
        self.label(row.wallet_label.as_deref())?;

        let fiat = row.fiat.as_ref();
        let source = match fiat.map(|f| f.source) {
            Some(PriceSource::User) => "user",
            Some(PriceSource::CoinGeckoDaily) => "coingecko_daily",
            None => "",
        };
        let money = |value: Option<Decimal>| -> Result<String, CsvError> {
            let Some(amount) = value else {
                return Ok(String::new());
            };
            let digits = row
                .fiat_currency
                .ok_or(CsvError::InvalidData)?
                .decimal_places();
            Ok(format!("{amount:.digits$}"))
        };
        for cell in [
            "", // transaction label
            "", // category
            &native(row.owned_input_total),
            &native(row.owned_output_total),
            row.fiat_currency
                .as_ref()
                .map(CurrencyCode::code)
                .unwrap_or_default(),
            &fiat.map(|f| f.rate.to_string()).unwrap_or_default(),
            source,
            &money(fiat.map(|f| f.amount))?,
            &money(fiat.and_then(|f| f.amount_excluding_fee))?,
            &money(fiat.and_then(|f| f.fee))?,
            match row.address_detail {
                AddressDetail::Complete => "complete",
                AddressDetail::Partial => "partial",
            },
        ] {
            self.push(cell)?;
            self.push(",")?;
        }
        self.addresses(
            row.inputs
                .iter()
                .filter_map(|input| input.address.as_deref()),
        )?;
        self.addresses(
            row.outputs
                .iter()
                .filter_map(|output| output.address.as_deref()),
        )?;
        self.positions(&row.inputs)?;
        self.push(",")?;
        self.positions(&row.outputs)?;
        self.push("\r\n")
    }
}
