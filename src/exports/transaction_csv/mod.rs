use crate::amounts::UnsignedAmount;
use crate::models::CurrencyCode;
use crate::transactions::{AccountTransactionDirection, PriceSource, TxHash};
use crate::wallets::{Network, WalletAccountId};
use rust_decimal::Decimal;

mod evidence;
pub(crate) use evidence::{
    AddressDetails, CanonicalFacts, Movement, RawEvidence, RawInput, RawOutput, check_movement,
    resolve_details,
};

mod selection;
pub(crate) use selection::{BalanceBasis, PublishedRow, SelectedRow, Selection, select_rows};

mod writer;
pub(crate) use writer::write_csv;

#[cfg(all(test, feature = "server", not(bitgarth_db_unit_only)))]
mod tests;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CsvError {
    InvalidData,
    Arithmetic,
    Encoding,
    TooLarge,
}

pub(crate) struct StatementRow {
    pub timestamp: jiff::Zoned,
    pub txid: TxHash,
    pub status: StatementStatus,
    pub direction: AccountTransactionDirection,
    pub network: Network,
    pub account_id: WalletAccountId,
    pub account_label: Option<String>,
    pub wallet_label: Option<String>,
    pub amount: i128,
    pub amount_excluding_fee: Option<i128>,
    pub fee: Option<UnsignedAmount>,
    pub network_fee: Option<UnsignedAmount>,
    pub owned_input_total: Option<UnsignedAmount>,
    pub owned_output_total: Option<UnsignedAmount>,
    pub fiat_currency: Option<CurrencyCode>,
    pub fiat: Option<FiatValues>,
    pub address_detail: AddressDetail,
    pub inputs: Vec<Input>,
    pub outputs: Vec<Output>,
}

pub(crate) enum StatementStatus {
    Confirmed {
        block_height: Option<u64>,
        block_hash: Option<bitcoin::BlockHash>,
        balance: Option<UnsignedAmount>,
    },
    Pending,
}

pub(crate) struct FiatValues {
    pub rate: Decimal,
    pub source: PriceSource,
    pub amount: Decimal,
    pub amount_excluding_fee: Option<Decimal>,
    pub fee: Option<Decimal>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AddressDetail {
    Complete,
    Partial,
}

#[derive(Clone, serde::Serialize)]
pub(crate) struct Input {
    pub index: u32,
    pub prev_txid: Option<TxHash>,
    pub prev_vout: Option<u32>,
    pub address: Option<String>,
    #[serde(serialize_with = "writer::serialize_value")]
    pub value: Option<UnsignedAmount>,
    pub owned: Option<bool>,
}

#[derive(Clone, serde::Serialize)]
pub(crate) struct Output {
    pub index: u32,
    pub address: Option<String>,
    #[serde(serialize_with = "writer::serialize_value")]
    pub value: Option<UnsignedAmount>,
    pub owned: Option<bool>,
}
