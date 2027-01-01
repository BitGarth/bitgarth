use super::{AddressDetail, CsvError, Input, Output, PublishedRow};
use crate::amounts::UnsignedAmount;
use crate::transactions::{ChainTransactionStatus, TxHash};
use std::collections::{HashMap, HashSet};

/// Current tracked edges for one transaction. An absent chain record has no
/// status. A present record may have zero owned positions on either side.
#[derive(Default)]
pub(crate) struct CanonicalFacts {
    pub status: Option<ChainTransactionStatus>,
    pub block_height: Option<i64>,
    pub block_time: Option<jiff::Timestamp>,
    pub block_hash: Option<bitcoin::BlockHash>,
    pub network_fee: Option<UnsignedAmount>,
    pub inputs: Vec<Input>,
    pub outputs: Vec<Output>,
}

/// Only immutable fields survive normalization. Array offsets are the original
/// positions. Missing arrays stay empty and cannot establish completeness.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum RawEvidence {
    Malformed,
    Transaction {
        txid: TxHash,
        inputs: Vec<RawInput>,
        outputs: Vec<RawOutput>,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum RawInput {
    Coinbase,
    Spend {
        prev_txid: Option<TxHash>,
        prev_vout: Option<u32>,
        address: Option<String>,
        value: Option<UnsignedAmount>,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RawOutput {
    pub address: Option<String>,
    pub value: Option<UnsignedAmount>,
}

pub(crate) struct AddressDetails {
    pub address_detail: AddressDetail,
    pub inputs: Vec<Input>,
    pub outputs: Vec<Output>,
    exclusive_spend: bool,
}

pub(crate) struct Movement {
    pub amount: i128,
    pub owned_input_total: Option<UnsignedAmount>,
    pub owned_output_total: Option<UnsignedAmount>,
    pub network_fee: Option<UnsignedAmount>,
    pub fee: Option<UnsignedAmount>,
    pub amount_excluding_fee: Option<i128>,
    pub lagging: bool,
}

impl Movement {
    /// Tracked inputs alone cannot rule out other spenders. Only the selected
    /// rows get full input evidence after the ledger has been checked.
    pub(crate) fn with_details(mut self, details: &AddressDetails) -> Result<Self, CsvError> {
        if !self.lagging && self.owned_input_total.is_some() && details.exclusive_spend {
            self.fee = self.network_fee;
            if let Some(fee) = self.fee {
                self.amount_excluding_fee = Some(
                    self.amount
                        .checked_add(signed(fee)?)
                        .ok_or(CsvError::Arithmetic)?,
                );
            }
        }
        Ok(self)
    }
}

fn signed(amount: UnsignedAmount) -> Result<i128, CsvError> {
    amount.value().try_into().map_err(|_| CsvError::Arithmetic)
}

// Every canonical index occurs once (unique per tx and side). Replaying
// ownership against each position preserves repeated payments to one address.
fn total<'a>(
    edges: impl Iterator<Item = (Option<&'a str>, Option<UnsignedAmount>, Option<bool>)>,
    published: Option<&[String]>,
) -> Result<Option<UnsignedAmount>, CsvError> {
    let mut coverage = published.map(|addresses| {
        addresses
            .iter()
            .map(|a| (a.as_str(), false))
            .collect::<HashMap<_, _>>()
    });
    let mut sum = UnsignedAmount::zero();
    for (address, value, owned) in edges {
        if let Some(addresses) = &mut coverage {
            let Some(address) = address else {
                return Ok(None);
            };
            let Some(seen) = addresses.get_mut(address) else {
                continue;
            };
            *seen = true;
        } else if owned != Some(true) {
            if owned.is_none() {
                return Ok(None);
            }
            continue;
        }
        let Some(value) = value else { return Ok(None) };
        sum = sum.checked_add(value).map_err(|_| CsvError::Arithmetic)?;
    }
    Ok(coverage
        .is_none_or(|set| set.values().all(|seen| *seen))
        .then_some(sum))
}

pub(crate) fn check_movement(
    row: &PublishedRow,
    facts: &CanonicalFacts,
) -> Result<Movement, CsvError> {
    let mut movement = Movement {
        amount: row.balance_delta,
        owned_input_total: None,
        owned_output_total: None,
        network_fee: facts.network_fee,
        fee: None,
        amount_excluding_fee: None,
        lagging: false,
    };
    if facts.status.is_none() {
        return Ok(movement);
    }
    let inputs = || {
        facts
            .inputs
            .iter()
            .map(|i| (i.address.as_deref(), i.value, i.owned))
    };
    let outputs = || {
        facts
            .outputs
            .iter()
            .map(|o| (o.address.as_deref(), o.value, o.owned))
    };
    let input = total(inputs(), None)?;
    let output = total(outputs(), None)?;
    let published_input = total(inputs(), Some(&row.from_addresses))?;
    let published_output = total(outputs(), Some(&row.to_addresses))?;
    let published_matches = match (published_input, published_output) {
        _ if row.from_addresses.is_empty() && row.to_addresses.is_empty() => Some(false),
        (Some(i), Some(o)) => Some(signed(o)? - signed(i)? == row.balance_delta),
        _ => None,
    };
    if let (Some(i), Some(o)) = (input, output)
        && signed(o)? - signed(i)? != row.balance_delta
    {
        if published_matches != Some(true) {
            return Err(CsvError::InvalidData);
        }
        movement.lagging = true;
        return Ok(movement);
    }
    // Discovery can increase both sides equally. Preserve the valid balance
    // and report gross amounts from the same publication as the owned flags.
    if published_matches != Some(false) {
        movement.owned_input_total = input.and(published_input);
        movement.owned_output_total = output.and(published_output);
    }
    if facts.network_fee == Some(UnsignedAmount::zero())
        || (movement.owned_input_total == Some(UnsignedAmount::zero())
            && row.from_addresses.is_empty()
            && !row.to_addresses.is_empty())
    {
        movement.fee = Some(UnsignedAmount::zero());
        movement.amount_excluding_fee = Some(row.balance_delta);
    }
    Ok(movement)
}

fn covered<'a>(published: &HashSet<&str>, observed: impl Iterator<Item = &'a str>) -> bool {
    published.is_empty() || published.is_subset(&observed.collect())
}

// Each side has its own published address set. If one is contradictory,
// retain positive matches but don't infer exclusions from that set.
fn apply_ownership(
    row: &PublishedRow,
    inputs: &mut [Input],
    outputs: &mut [Output],
    coinbase: bool,
) -> bool {
    let from = row
        .from_addresses
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    let to = row
        .to_addresses
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    // A negative movement cannot have an empty source set, nor a positive
    // movement an empty destination set. A missing set proves no exclusions.
    let known_from = (!from.is_empty() || (!to.is_empty() && row.balance_delta >= 0))
        && covered(&from, inputs.iter().filter_map(|i| i.address.as_deref()));
    let known_to = (!to.is_empty() || (!from.is_empty() && row.balance_delta <= 0))
        && covered(&to, outputs.iter().filter_map(|o| o.address.as_deref()));
    for input in inputs {
        input.owned = match input.address.as_deref() {
            Some(a) if from.contains(a) => Some(true),
            Some(_) => known_from.then_some(false),
            None => coinbase.then_some(false),
        };
    }
    for output in outputs {
        output.owned = match output.address.as_deref() {
            Some(a) if to.contains(a) => Some(true),
            Some(_) => known_to.then_some(false),
            None => Some(false),
        };
    }
    known_from && known_to
}

// A raw observation can omit a trailing external input without disturbing a
// single tracked index. Check conservation before treating the set as complete.
fn consistent_amounts(inputs: &[Input], outputs: &[Output], fee: Option<UnsignedAmount>) -> bool {
    let spent = inputs
        .iter()
        .try_fold(0u128, |sum, i| sum.checked_add(i.value?.value()));
    let paid = outputs
        .iter()
        .try_fold(0u128, |sum, o| sum.checked_add(o.value?.value()));
    let Some(difference) = spent.zip(paid).and_then(|(i, o)| i.checked_sub(o)) else {
        return false;
    };
    fee.is_none_or(|f| f.value() == difference)
}

pub(crate) fn resolve_details(
    row: &PublishedRow,
    facts: &CanonicalFacts,
    heads: &[RawEvidence],
) -> AddressDetails {
    let fallback = || {
        let mut inputs = facts.inputs.clone();
        let mut outputs = facts.outputs.clone();
        inputs.sort_unstable_by_key(|i| i.index);
        outputs.sort_unstable_by_key(|o| o.index);
        apply_ownership(row, &mut inputs, &mut outputs, false);
        AddressDetails {
            address_detail: AddressDetail::Partial,
            inputs,
            outputs,
            exclusive_spend: false,
        }
    };
    let Some(
        head @ RawEvidence::Transaction {
            txid,
            inputs,
            outputs,
        },
    ) = heads.first()
    else {
        return fallback();
    };
    if txid != &row.txid || heads.iter().skip(1).any(|h| h != head) {
        return fallback();
    }
    let mut outpoints = HashSet::new();
    let mut full_inputs = !inputs.is_empty();
    let mut resolved_inputs = Vec::with_capacity(inputs.len());
    for (index, input) in inputs.iter().enumerate() {
        let Ok(index) = u32::try_from(index) else {
            return fallback();
        };
        let entry = match input {
            RawInput::Coinbase if inputs.len() == 1 => Input {
                index,
                prev_txid: None,
                prev_vout: None,
                address: None,
                value: None,
                owned: Some(false),
            },
            RawInput::Coinbase => return fallback(),
            RawInput::Spend {
                prev_txid,
                prev_vout,
                address,
                value,
            } => {
                if let (Some(txid), Some(vout)) = (prev_txid, prev_vout)
                    && !outpoints.insert((txid, vout))
                {
                    return fallback();
                }
                full_inputs &= prev_txid.is_some()
                    && prev_vout.is_some()
                    && value.is_some()
                    && address.is_some();
                Input {
                    index,
                    prev_txid: prev_txid.clone(),
                    prev_vout: *prev_vout,
                    address: address.clone(),
                    value: *value,
                    owned: None,
                }
            }
        };
        resolved_inputs.push(entry);
    }
    let mut resolved_outputs = Vec::with_capacity(outputs.len());
    for (index, output) in outputs.iter().enumerate() {
        let Ok(index) = u32::try_from(index) else {
            return fallback();
        };
        resolved_outputs.push(Output {
            index,
            address: output.address.clone(),
            value: output.value,
            owned: None,
        });
    }
    let coinbase = matches!(inputs.as_slice(), [RawInput::Coinbase]);
    let ownership = apply_ownership(row, &mut resolved_inputs, &mut resolved_outputs, coinbase);
    let mut matched_owned = 0;
    for i in &facts.inputs {
        let Some(raw) = resolved_inputs.get(i.index as usize) else {
            return fallback();
        };
        if raw.prev_txid != i.prev_txid
            || raw.prev_vout != i.prev_vout
            || raw.address != i.address
            || i.value.is_some() && raw.value != i.value
        {
            return fallback();
        }
        full_inputs &= i.value.is_some();
        matched_owned += usize::from(raw.owned == Some(true));
    }
    for o in &facts.outputs {
        let Some(raw) = resolved_outputs.get(o.index as usize) else {
            return fallback();
        };
        if raw.address != o.address || raw.value != o.value {
            return fallback();
        }
        matched_owned += usize::from(raw.owned == Some(true));
    }
    // Canonical indices are unique. Extra raw positions cannot establish
    // ownership merely by repeating a published address.
    let claimed_owned = resolved_inputs
        .iter()
        .map(|i| i.owned)
        .chain(resolved_outputs.iter().map(|o| o.owned))
        .filter(|owned| *owned == Some(true))
        .count();
    if matched_owned != claimed_owned {
        return fallback();
    }
    let complete = ownership
        && full_inputs
        && !resolved_outputs.is_empty()
        && resolved_outputs.iter().all(|o| o.value.is_some())
        && (coinbase || consistent_amounts(&resolved_inputs, &resolved_outputs, facts.network_fee));
    let exclusive_spend = complete
        && facts.inputs.len() == inputs.len()
        && facts.inputs.iter().all(|i| i.owned == Some(true))
        && resolved_inputs.iter().all(|i| i.owned == Some(true));
    AddressDetails {
        address_detail: if complete {
            AddressDetail::Complete
        } else {
            AddressDetail::Partial
        },
        inputs: resolved_inputs,
        outputs: resolved_outputs,
        exclusive_spend,
    }
}
