use super::*;
use crate::models::UserTimezone;
use crate::report_dates::{LocalReportDateRange, calendar_year_range};
use crate::transactions::AccountTransactionDirection::{Incoming, Outgoing, SelfTransfer};
use crate::transactions::ChainTransactionStatus::{Confirmed, Dropped, Failed, Pending};

const SAVINGS: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/docs/user/examples/savings-bitcoin-2025.csv"
));

fn sats(value: u128) -> UnsignedAmount {
    UnsignedAmount::from_u128(value)
}

fn input(index: u32, txid: &str, vout: u32, address: &str, value: u128, owned: bool) -> Input {
    Input {
        index,
        prev_txid: Some(TxHash::parse(txid).unwrap()),
        prev_vout: Some(vout),
        address: Some(address.into()),
        value: Some(sats(value)),
        owned: Some(owned),
    }
}

fn output(index: u32, address: &str, value: u128, owned: bool) -> Output {
    Output {
        index,
        address: Some(address.into()),
        value: Some(sats(value)),
        owned: Some(owned),
    }
}

fn confirmed(height: u64, hash: &str, balance: u128) -> StatementStatus {
    StatementStatus::Confirmed {
        block_height: Some(height),
        block_hash: Some(hash.parse().unwrap()),
        balance: Some(sats(balance)),
    }
}

fn fiat(rate: i64, source: PriceSource, cents: i64, split: Option<(i64, i64)>) -> FiatValues {
    FiatValues {
        rate: rate.into(),
        source,
        amount: Decimal::new(cents, 2),
        amount_excluding_fee: split.map(|(amount, _)| Decimal::new(amount, 2)),
        fee: split.map(|(_, fee)| Decimal::new(fee, 2)),
    }
}

fn savings_rows() -> [StatementRow; 5] {
    const RECEIPT: &str = "0e8380644d158af6683bd1b6daaa099588bb9fdfe3a0b31e4b37c03c409d80e3";
    const PAYMENT: &str = "1c2ce301a6e6ddf5116dda5c1838aa3ecd0090a39aa34997aa5bd7c9cbebd257";
    const FIRST: &str = "1LFz2sLQYcRXuJ16qtssyRmHWZYBzf5d3B";
    const SECOND: &str = "17eaexRH1JfshhoSZ6UvV5Aj3wtYStTqsy";
    const THIRD: &str = "1FDSVX6nxdEFq5HGjcZoP2JPswAca7Y9Pc";
    const CHANGE: &str = "16BUADHdTEuwdR2KexENanMGqZwN2mxQiu";

    let base = |txid: &str, local: &str| StatementRow {
        timestamp: format!("2025-12-{local}[Europe/Amsterdam]")
            .parse()
            .unwrap(),
        txid: TxHash::parse(txid).unwrap(),
        status: StatementStatus::Pending,
        direction: Incoming,
        network: Network::Mainnet,
        account_id: "01JGFJJZ00DQJQJWQGJ8NDZSM6".parse().unwrap(),
        account_label: Some("Savings".into()),
        wallet_label: Some("Cold storage".into()),
        amount: 0,
        amount_excluding_fee: None,
        fee: None,
        network_fee: Some(sats(500)),
        owned_input_total: Some(sats(0)),
        owned_output_total: None,
        fiat_currency: CurrencyCode::from_code("EUR"),
        fiat: None,
        address_detail: AddressDetail::Complete,
        inputs: vec![],
        outputs: vec![],
    };

    [
        StatementRow {
            status: confirmed(
                929320,
                "0000000000000000000848d94295e8eadbc3078842f2eeefe1ec6678c95adab3",
                310500,
            ),
            amount: 310500,
            amount_excluding_fee: Some(310500),
            fee: Some(sats(0)),
            owned_output_total: Some(sats(310500)),
            fiat: Some(fiat(
                80000,
                PriceSource::CoinGeckoDaily,
                24840,
                Some((24840, 0)),
            )),
            inputs: vec![input(
                0,
                "d8bff55db65b4833a387e2b8be84a5e5363ecd4354b6b16c8769d6babeefb5df",
                0,
                "1MG835HrDUVTCNGxrUd87zQDfhD6W7iLkf",
                311000,
                false,
            )],
            outputs: vec![
                output(0, FIRST, 150000, true),
                output(1, SECOND, 100500, true),
                output(2, THIRD, 60000, true),
            ],
            ..base(RECEIPT, "27T00:15:00")
        },
        StatementRow {
            status: confirmed(
                929534,
                "000000000000000000041813063ad5b20e40bc34e64d0ce8443909c41c659504",
                210000,
            ),
            direction: Outgoing,
            amount: -100500,
            amount_excluding_fee: Some(-100000),
            fee: Some(sats(500)),
            owned_input_total: Some(sats(150000)),
            owned_output_total: Some(sats(49500)),
            fiat: Some(fiat(84000, PriceSource::User, -8442, Some((-8400, 42)))),
            inputs: vec![input(0, RECEIPT, 0, FIRST, 150000, true)],
            outputs: vec![
                output(0, "1MyGDu5PdV5i4i2itFByrQwLWt22GjtbhE", 100000, false),
                output(1, CHANGE, 49500, true),
            ],
            ..base(PAYMENT, "28T11:20:00")
        },
        StatementRow {
            status: confirmed(
                929692,
                "0000000000000000000f8ecc6724b7cdfdaad87bc3f325fe7b38abbc49ca6c6f",
                209500,
            ),
            direction: SelfTransfer,
            amount: -500,
            amount_excluding_fee: Some(0),
            fee: Some(sats(500)),
            owned_input_total: Some(sats(150000)),
            owned_output_total: Some(sats(149500)),
            fiat: Some(fiat(85000, PriceSource::CoinGeckoDaily, -43, Some((0, 43)))),
            inputs: vec![
                input(0, PAYMENT, 1, CHANGE, 49500, true),
                input(1, RECEIPT, 1, SECOND, 100500, true),
            ],
            outputs: vec![output(
                0,
                "1EQeP8uEM74QsY6cPxMSLBdg8r3pxtEVvH",
                149500,
                true,
            )],
            ..base(
                "b2bb664a303293b02997b2a2fcf8ecd82d5f8b8804f2fa6b1fba885bd0d7d013",
                "29T13:35:10",
            )
        },
        StatementRow {
            status: confirmed(
                929815,
                "00000000000000000007983d3c7076cf7546b1fa380ae691b6bcb6b699bedeb1",
                159500,
            ),
            direction: Outgoing,
            amount: -50000,
            network_fee: Some(sats(800)),
            owned_input_total: Some(sats(60000)),
            owned_output_total: Some(sats(10000)),
            fiat: Some(fiat(88000, PriceSource::CoinGeckoDaily, -4400, None)),
            inputs: vec![
                input(0, RECEIPT, 2, THIRD, 60000, true),
                input(
                    1,
                    "8ba502163eb409d2d3073b7420b276a3d7181cb0e1a8cdb3d82366f5927bc847",
                    0,
                    "1HEGpH1osHcRkCn2UatSnwU14QR5ASGo4v",
                    100000,
                    false,
                ),
            ],
            outputs: vec![
                output(0, "1Q5LYSwTYHNopqEzwB1nf8gqJLqjcuxwh8", 149200, false),
                output(1, "1Bh7iCzjK4nXVcfo8SuuuRG1p3jHsvxmLa", 10000, true),
            ],
            ..base(
                "0b2a873d639cd24357090b2abeaeb77134ab0cfe29b54d97d2566ab58926aefd",
                "30T10:05:00",
            )
        },
        StatementRow {
            amount: 25001,
            amount_excluding_fee: Some(25001),
            fee: Some(sats(0)),
            owned_output_total: Some(sats(25001)),
            inputs: vec![input(
                0,
                "208574bf5317b3d3c2047db48559fc440a51e161d98dc3f4a815eb15d25b1f88",
                0,
                "1EDgb1hnLmfEWMMb37NmUMAEBXtDHsn2uS",
                25501,
                false,
            )],
            outputs: vec![output(0, "1Nf5KX8RMTez9o8ft6TKJvrt89UNJvfigq", 25001, true)],
            ..base(
                "5bddd4c3b77d69354573c8d5300f6086e67a60afdfa5c39272d205a0a0f95968",
                "31T22:40:00",
            )
        },
    ]
}

#[test]
fn savings_bytes() {
    let actual = write_csv(savings_rows(), SAVINGS.len()).unwrap();
    assert_eq!(actual.as_bytes(), SAVINGS);
}

#[test]
fn header_only() {
    let end = SAVINGS.iter().position(|&b| b == b'\n').unwrap() + 1;
    assert_eq!(write_csv([], end).unwrap().as_bytes(), &SAVINGS[..end]);
    assert_eq!(write_csv([], end - 1), Err(CsvError::TooLarge));
}

#[test]
fn formula_labels() {
    for label in [
        "=1",
        "+1",
        "-1",
        "@x",
        " ＝1",
        " ＋1",
        "－1",
        "＠x",
        "\u{0001}\u{2003}=1",
        "\ttext",
        "\rtext",
        "\ntext",
    ] {
        let [_, mut row, ..] = savings_rows();
        row.account_label = Some(label.into());
        row.wallet_label = Some("  =Sparen, \"€\"\r\nregel".into());
        let actual = write_csv([row], usize::MAX).unwrap();
        let escaped = if label.starts_with(['\r', '\n']) {
            format!("\"'{label}\"")
        } else {
            format!("'{label}")
        };
        assert!(actual.contains(&format!(",{escaped},\"'  =Sparen, \"\"€\"\"\r\nregel\",,,")));
        assert!(actual.contains(",Sent Bitcoin,-0.00100500,BTC,"));
    }
}

#[test]
fn native_extremes() {
    use bitcoin::{Denomination, SignedAmount};
    for (raw, btc) in [
        (0, "0.00000000"),
        (1, "0.00000001"),
        (-1, "-0.00000001"),
        (2_099_999_999_999_999, "20999999.99999999"),
    ] {
        let export = |display: &str, unit| {
            let value = SignedAmount::from_str_in(display, unit).unwrap().to_sat();
            assert_eq!(value, raw);
            let [mut row, ..] = savings_rows();
            row.amount = i128::from(value);
            row.outputs[0].value = Some(sats(row.amount.unsigned_abs()));
            write_csv([row], usize::MAX).unwrap()
        };
        let csv = export(btc, Denomination::Bitcoin);
        assert_eq!(csv, export(&raw.to_string(), Denomination::Satoshi));
        let amount = csv.lines().nth(1).unwrap().split(',').nth(2).unwrap();
        assert_eq!(amount, btc);
        assert_eq!(
            amount.parse::<Decimal>().unwrap() * Decimal::from(100_000_000),
            Decimal::from(raw)
        );
        assert!(csv.contains(&format!(
            "\"\"value\"\":\"\"{}\"\"",
            btc.trim_start_matches('-')
        )));
    }
}

#[test]
fn partial_positions() {
    let [mut row, ..] = savings_rows();
    row.address_detail = AddressDetail::Partial;
    row.inputs.clear();
    row.outputs[1].address = None;
    row.outputs[1].owned = None;
    row.outputs[1].value = None;
    row.outputs[2].address = row.outputs[0].address.clone();
    let csv = write_csv([row], usize::MAX).unwrap();
    assert!(csv.contains(
        ",partial,,1LFz2sLQYcRXuJ16qtssyRmHWZYBzf5d3B 1LFz2sLQYcRXuJ16qtssyRmHWZYBzf5d3B,[],"
    ));
    assert!(csv.contains(r#"{""index"":1,""address"":null,""value"":null,""owned"":null}"#));
}

#[test]
fn utc_fraction_and_fiat_scale() {
    let [mut row, ..] = savings_rows();
    row.timestamp = "2025-12-26T23:15:00.123400[UTC]".parse().unwrap();
    row.account_label = None;
    row.wallet_label = None;
    row.fiat.as_mut().unwrap().fee = Some(Decimal::ZERO);
    let csv = write_csv([row], usize::MAX).unwrap();
    assert!(csv.contains(",2025-12-26T23:15:00.123400+00:00,"));
    assert!(csv.contains("01JGFJJZ00DQJQJWQGJ8NDZSM6,,,,,0.00000000,"));
    assert!(csv.contains(",248.40,248.40,0.00,"));
}

#[test]
fn invalid_cells() {
    let [mut address, mut amount, ..] = savings_rows();
    address.outputs[0].address = Some("=1".into());
    assert_eq!(write_csv([address], usize::MAX), Err(CsvError::InvalidData));
    amount.amount = i128::MIN;
    assert_eq!(write_csv([amount], usize::MAX), Err(CsvError::Arithmetic));
}

#[test]
fn writer_limit() {
    let full = write_csv(savings_rows(), usize::MAX).unwrap();
    for limit in [0, full.len() / 2, full.len() - 2, full.len() - 1] {
        assert_eq!(write_csv(savings_rows(), limit), Err(CsvError::TooLarge));
    }
    assert_eq!(write_csv(savings_rows(), full.len()).unwrap(), full);
}

fn published(id: i64, at: &str, delta: i128, balance: u128) -> PublishedRow {
    let occurred_at = at.parse().unwrap();
    PublishedRow {
        txid: TxHash::parse(&format!("{id:064x}")).unwrap(),
        block_height: Some(id),
        occurred_at,
        first_seen_at: occurred_at,
        balance_delta: delta,
        closing_balance: Some(sats(balance)),
        status: Confirmed,
        direction: if delta < 0 { Outgoing } else { Incoming },
        from_addresses: vec![],
        to_addresses: vec![],
    }
}

fn period(from: &str, to: &str) -> Selection {
    Selection {
        range: Some(LocalReportDateRange::new(from.parse().unwrap(), to.parse().unwrap()).unwrap()),
        ..ALL
    }
}

const ALL: Selection = Selection {
    range: None,
    timezone: UserTimezone::UTC,
    include_pending: false,
};

fn indices(rows: &[SelectedRow]) -> Vec<usize> {
    rows.iter().map(|r| r.index).collect()
}

fn evidence(mut example: StatementRow) -> (PublishedRow, CanonicalFacts, RawEvidence) {
    let head = RawEvidence::Transaction {
        txid: example.txid.clone(),
        inputs: example
            .inputs
            .iter()
            .map(|i| RawInput::Spend {
                prev_txid: i.prev_txid.clone(),
                prev_vout: i.prev_vout,
                address: i.address.clone(),
                value: i.value,
            })
            .collect(),
        outputs: example
            .outputs
            .iter()
            .map(|o| RawOutput {
                address: o.address.clone(),
                value: o.value,
            })
            .collect(),
    };
    example.inputs.retain(|i| i.owned == Some(true));
    example.outputs.retain(|o| o.owned == Some(true));
    let row = PublishedRow {
        txid: example.txid,
        from_addresses: example
            .inputs
            .iter()
            .filter_map(|i| i.address.clone())
            .collect(),
        to_addresses: example
            .outputs
            .iter()
            .filter_map(|o| o.address.clone())
            .collect(),
        direction: example.direction,
        ..published(1, "2025-12-28T00:00:00Z", example.amount, 210000)
    };
    let facts = CanonicalFacts {
        status: Some(Confirmed),
        network_fee: example.network_fee,
        block_height: row.block_height,
        block_time: Some(row.occurred_at),
        block_hash: None,
        inputs: example.inputs,
        outputs: example.outputs,
    };
    (row, facts, head)
}

fn movement(row: &PublishedRow, facts: &CanonicalFacts, heads: &[RawEvidence]) -> Movement {
    let details: AddressDetails = resolve_details(row, facts, heads);
    check_movement(row, facts)
        .unwrap()
        .with_details(&details)
        .unwrap()
}

#[test]
fn shared_inputs() {
    let [_, sender, consolidation, shared, _] = savings_rows();
    let [_, mut receiver, ..] = savings_rows();
    receiver.inputs[0].owned = Some(false);
    receiver.outputs[0].owned = Some(true);
    receiver.outputs[1].owned = Some(false);
    receiver.direction = Incoming;
    receiver.amount = 100000;
    receiver.amount_excluding_fee = Some(100000);
    receiver.fee = Some(sats(0));
    receiver.owned_input_total = Some(sats(0));
    receiver.owned_output_total = Some(sats(100000));
    assert_eq!(sender.txid, receiver.txid);
    let mut net = 0;
    for (index, example) in [sender, receiver, consolidation, shared]
        .into_iter()
        .enumerate()
    {
        let expected = (
            example.owned_input_total,
            example.owned_output_total,
            example.fee,
            example.amount_excluding_fee,
        );
        let (row, mut facts, head) = evidence(example);
        let result = movement(&row, &facts, std::slice::from_ref(&head));
        assert_eq!(
            (
                result.owned_input_total,
                result.owned_output_total,
                result.fee,
                result.amount_excluding_fee
            ),
            expected
        );
        assert_eq!(result.amount, row.balance_delta);
        if index < 2 {
            net += result.amount;
        }
        facts.network_fee = None;
        assert_eq!(
            movement(&row, &facts, std::slice::from_ref(&head)).fee,
            (index == 1).then_some(sats(0))
        );
        facts.network_fee = Some(sats(0));
        assert_eq!(movement(&row, &facts, &[head]).fee, Some(sats(0)));
    }
    assert_eq!(net, -500);
}

#[test]
fn raw_ownership_requires_canonical_positions_on_both_sides() {
    let [_, sender, _, mut shared, _] = savings_rows();
    let (row, facts, mut head) = evidence(sender);
    let RawEvidence::Transaction { outputs, .. } = &mut head else {
        unreachable!()
    };
    outputs[0].address = outputs[1].address.clone();
    let heads = [head];
    let details = resolve_details(&row, &facts, &heads);
    assert_eq!(details.address_detail, AddressDetail::Partial);
    assert_eq!(details.outputs.len(), 1);
    assert_eq!(details.outputs[0].index, 1);
    assert_eq!(movement(&row, &facts, &heads).fee, None);

    shared.inputs[1].address = shared.inputs[0].address.clone();
    let (row, facts, head) = evidence(shared);
    let details = resolve_details(&row, &facts, &[head]);
    assert_eq!(details.address_detail, AddressDetail::Partial);
    assert_eq!(details.inputs.len(), 1);
}

#[test]
fn offsetting_discovery_keeps_published_gross_totals_and_receiver_fee() {
    let [mut receipt, ..] = savings_rows();
    receipt.amount = 100000;
    receipt.inputs[0].value = Some(sats(100500));
    receipt
        .inputs
        .push(input(1, &"1".repeat(64), 1, "discovered", 20000, true));
    receipt.outputs.truncate(2);
    receipt.outputs[0].value = Some(sats(100000));
    receipt.outputs[1].value = Some(sats(20000));
    let (mut row, facts, head) = evidence(receipt);
    row.from_addresses.clear();
    row.to_addresses.truncate(1);
    let heads = [head];
    let details = resolve_details(&row, &facts, &heads);
    assert_eq!(details.address_detail, AddressDetail::Complete);
    assert_eq!(details.inputs[1].owned, Some(false));
    assert_eq!(details.outputs[1].owned, Some(false));
    let m = movement(&row, &facts, &heads);
    assert!(!m.lagging);
    assert_eq!(m.owned_input_total, Some(sats(0)));
    assert_eq!(m.owned_output_total, Some(sats(100000)));
    assert_eq!(m.fee, Some(sats(0)));
    assert_eq!(m.amount_excluding_fee, Some(100000));
}

#[test]
fn discovery_preserves_published_ownership() {
    for (fee, split) in [(500, false), (0, false), (500, true)] {
        let [mut receipt, ..] = savings_rows();
        receipt.inputs[0].value = Some(sats(120000 + fee));
        receipt.network_fee = Some(sats(fee));
        receipt.outputs[0].value = Some(sats(100000));
        receipt.outputs[1].value = Some(sats(if split { 10000 } else { 20000 }));
        if split {
            receipt.outputs[2].address = receipt.outputs[1].address.clone();
            receipt.outputs[2].value = Some(sats(10000));
        } else {
            receipt.outputs.pop();
        }
        let (mut row, facts, head) = evidence(receipt);
        row.balance_delta = 100000;
        row.to_addresses.truncate(1);
        let heads = [head];
        let m = movement(&row, &facts, &heads);
        assert!(m.lagging);
        assert_eq!((m.amount, m.network_fee), (100000, Some(sats(fee))));
        assert_eq!(
            (
                m.owned_input_total,
                m.owned_output_total,
                m.fee,
                m.amount_excluding_fee
            ),
            (None, None, None, None)
        );
        let details = resolve_details(&row, &facts, &heads);
        assert_eq!(details.address_detail, AddressDetail::Complete);
        assert_eq!(details.inputs[0].owned, Some(false));
        for o in details.outputs {
            assert_eq!(o.owned, Some(o.index == 0));
        }
        row.to_addresses
            .push(facts.outputs[1].address.clone().unwrap());
        row.balance_delta = 120000;
        let m = movement(&row, &facts, &heads);
        assert!(!m.lagging);
        assert_eq!(
            (m.amount, m.owned_output_total, m.fee),
            (120000, Some(sats(120000)), Some(sats(0)))
        );
        assert!(
            resolve_details(&row, &facts, &heads)
                .outputs
                .iter()
                .all(|o| o.owned == Some(true))
        );
    }
}

#[test]
fn incomplete_evidence_does_not_assign_the_network_fee() {
    let [_, sender, _, shared, _] = savings_rows();
    let (row, facts, mut head) = evidence(shared);
    let RawEvidence::Transaction { inputs, .. } = &mut head else {
        unreachable!()
    };
    inputs.pop();
    let heads = [head];
    let details = resolve_details(&row, &facts, &heads);
    let m = movement(&row, &facts, &heads);
    assert_eq!((m.fee, m.amount_excluding_fee), (None, None));
    assert_eq!((m.amount, m.network_fee), (-50000, Some(sats(800))));
    assert_eq!(details.address_detail, AddressDetail::Partial);

    let (row, mut facts, head) = evidence(sender);
    facts.network_fee = Some(sats(501));
    let heads = [head];
    assert_eq!(movement(&row, &facts, &heads).fee, None);
    assert_eq!(
        resolve_details(&row, &facts, &heads).address_detail,
        AddressDetail::Partial
    );
}

#[test]
fn incomplete_evidence_marks_unresolved_ownership_by_side() {
    let [receipt, sender, ..] = savings_rows();
    let (mut row, facts, head) = evidence(receipt);
    row.to_addresses = vec![sender.outputs[1].address.clone().unwrap()];
    let heads = [head];
    for observations in [&heads[..], &[]] {
        let details = resolve_details(&row, &facts, observations);
        assert_eq!(details.address_detail, AddressDetail::Partial);
        assert_eq!(details.outputs.len(), 3);
        assert!(details.outputs.iter().all(|o| o.owned.is_none()));
        assert_eq!(details.outputs[0].value, Some(sats(150000)));
    }
    assert_eq!(
        resolve_details(&row, &facts, &heads).inputs[0].owned,
        Some(false)
    );
    let (mut row, facts, head) = evidence(sender);
    row.from_addresses = row.to_addresses.clone();
    let details = resolve_details(&row, &facts, &[head]);
    assert_eq!(details.address_detail, AddressDetail::Partial);
    assert_eq!(details.inputs[0].owned, None);
    assert_eq!(details.outputs[0].owned, Some(false));
    assert_eq!(details.outputs[1].owned, Some(true));
}

#[test]
fn published_sets_are_side_specific() {
    let [_, mut sender, ..] = savings_rows();
    sender.outputs[1].address = sender.inputs[0].address.clone();
    let (mut row, facts, head) = evidence(sender);
    row.from_addresses.clear();
    row.balance_delta = 49500;
    let heads = [head];
    let details = resolve_details(&row, &facts, &heads);
    assert_eq!(details.inputs[0].owned, Some(false));
    assert_eq!(details.outputs[1].owned, Some(true));
    assert!(movement(&row, &facts, &heads).lagging);
    row.balance_delta -= 1;
    assert!(matches!(
        check_movement(&row, &facts),
        Err(CsvError::InvalidData)
    ));
    row.balance_delta = -100500;
    let details = resolve_details(&row, &facts, &heads);
    assert_eq!(details.address_detail, AddressDetail::Partial);
    assert_eq!(details.inputs[0].owned, None);
    assert_eq!(details.inputs[0].value, Some(sats(150000)));
}

#[test]
fn unexplained_satoshi() {
    let [_, sender, ..] = savings_rows();
    let (mut row, mut facts, head) = evidence(sender);
    row.balance_delta = -100501;
    for balance in [Some(sats(210000)), None] {
        row.closing_balance = balance;
        assert!(matches!(
            check_movement(&row, &facts),
            Err(CsvError::InvalidData)
        ));
    }
    facts.inputs[0].value = None;
    let m = movement(&row, &facts, &[head]);
    assert_eq!(
        (m.owned_input_total, m.fee, m.amount_excluding_fee),
        (None, None, None)
    );
    assert_eq!(m.owned_output_total, Some(sats(49500)));
    let m = movement(&row, &CanonicalFacts::default(), &[]);
    assert_eq!((m.owned_input_total, m.owned_output_total), (None, None));
}

#[test]
fn addressless_coinbase_and_uncertain_input() {
    let [receipt, ..] = savings_rows();
    let (row, facts, mut head) = evidence(receipt);
    let RawEvidence::Transaction {
        inputs, outputs, ..
    } = &mut head
    else {
        unreachable!()
    };
    inputs.clear();
    inputs.push(RawInput::Coinbase);
    outputs.push(RawOutput {
        address: None,
        value: Some(sats(0)),
    });
    let details = resolve_details(&row, &facts, std::slice::from_ref(&head));
    assert_eq!(details.address_detail, AddressDetail::Complete);
    let coinbase = &details.inputs[0];
    assert!(coinbase.prev_txid.is_none() && coinbase.prev_vout.is_none());
    assert!(coinbase.address.is_none() && coinbase.value.is_none());
    assert_eq!(coinbase.owned, Some(false));
    assert_eq!(details.outputs[3].address, None);
    assert_eq!(details.outputs[3].owned, Some(false));
    let RawEvidence::Transaction { inputs, .. } = &mut head else {
        unreachable!()
    };
    inputs[0] = RawInput::Spend {
        prev_txid: Some(TxHash::parse(&"1".repeat(64)).unwrap()),
        prev_vout: Some(1),
        address: None,
        value: Some(sats(311000)),
    };
    let details = resolve_details(&row, &facts, &[head]);
    assert_eq!(details.address_detail, AddressDetail::Partial);
    assert_eq!(details.inputs[0].owned, None);
    assert_eq!(details.inputs[0].value, Some(sats(311000)));
}

#[test]
fn immutable_evidence_only() {
    let [_, sender, ..] = savings_rows();
    let (row, mut facts, head) = evidence(sender);
    let block = (
        facts.block_height.take(),
        facts.block_time.take(),
        facts.block_hash.take(),
    );
    assert_eq!(block, (row.block_height, Some(row.occurred_at), None));
    facts.status = Some(Pending);
    assert_eq!(
        resolve_details(&row, &facts, std::slice::from_ref(&head)).address_detail,
        AddressDetail::Complete
    );
    for case in 0..6 {
        let mut bad = head.clone();
        let RawEvidence::Transaction {
            txid,
            inputs,
            outputs,
        } = &mut bad
        else {
            unreachable!()
        };
        let RawInput::Spend { prev_vout, .. } = &mut inputs[0] else {
            unreachable!()
        };
        match case {
            0 => *txid = TxHash::parse(&"1".repeat(64)).unwrap(),
            1 => *prev_vout = Some(5),
            2 => outputs[1].address = outputs[0].address.clone(),
            3 => outputs[1].value = Some(sats(1)),
            4 => outputs.clear(),
            _ => inputs.push(inputs[0].clone()),
        }
        let details = resolve_details(&row, &facts, &[bad]);
        assert_eq!(details.address_detail, AddressDetail::Partial);
        assert_eq!(details.outputs.len(), 1);
        assert_eq!(details.outputs[0].index, 1);
        assert_eq!(details.inputs[0].prev_vout, Some(0));
    }
}

#[test]
fn conflicting_heads() {
    let [_, sender, ..] = savings_rows();
    let (row, facts, head) = evidence(sender);
    let details = resolve_details(&row, &facts, &[head.clone(), head.clone()]);
    assert_eq!(details.address_detail, AddressDetail::Complete);
    assert_eq!((details.inputs.len(), details.outputs.len()), (1, 2));
    let mut conflict = head.clone();
    let RawEvidence::Transaction { outputs, .. } = &mut conflict else {
        unreachable!()
    };
    outputs[0].value = Some(sats(99999));
    for heads in [vec![], vec![RawEvidence::Malformed], vec![conflict, head]] {
        let d = resolve_details(&row, &facts, &heads);
        assert_eq!(d.address_detail, AddressDetail::Partial);
        assert_eq!(d.outputs.len(), 1);
        assert_eq!(d.outputs[0].index, 1);
        assert_eq!(movement(&row, &facts, &heads).fee, None);
    }
}

fn cross_year_rows() -> [PublishedRow; 5] {
    [
        published(1, "2025-12-30T00:00:00Z", 1, 1),
        published(2, "2026-01-01T04:00:00Z", 2, 3),
        published(3, "2025-12-31T23:00:00Z", 3, 6),
        published(4, "2026-01-01T00:00:00Z", 4, 10),
        published(5, "2026-01-02T00:00:00Z", 5, 15),
    ]
}

#[test]
fn cross_year_inversions() {
    let rows = cross_year_rows();
    let full = select_rows(&rows, ALL, BalanceBasis::PROVEN).unwrap();
    assert_eq!(
        full.iter()
            .map(|r| r.balance.map(UnsignedAmount::value))
            .collect::<Vec<_>>(),
        [Some(1), None, None, Some(10), Some(15)]
    );
    for (year, expected) in [(2025, vec![0, 2]), (2026, vec![1, 3, 4])] {
        let selection = Selection {
            range: calendar_year_range(year),
            ..ALL
        };
        let year_rows = select_rows(&rows, selection, BalanceBasis::PROVEN).unwrap();
        assert_eq!(indices(&year_rows), expected);
        assert_eq!(year_rows.iter().filter(|r| r.date_order_blank).count(), 1);
    }
    // A later local date on the first row affects even nonadjacent rows.
    let mut reversed = rows;
    reversed[0].occurred_at = "2026-01-03T00:00:00Z".parse().unwrap();
    assert!(
        select_rows(&reversed, ALL, BalanceBasis::PROVEN)
            .unwrap()
            .iter()
            .all(|r| r.date_order_blank)
    );
}

#[test]
fn inversion_depends_on_local_day() {
    let rows = [
        published(1, "2025-12-31T23:00:00Z", 1, 1),
        published(2, "2025-12-31T22:59:59Z", 1, 2),
    ];
    let utc = select_rows(&rows, ALL, BalanceBasis::PROVEN).unwrap();
    assert!(utc.iter().all(|r| r.balance.is_some()));
    let amsterdam = Selection {
        timezone: "Europe/Amsterdam".parse().unwrap(),
        ..ALL
    };
    let local = select_rows(&rows, amsterdam, BalanceBasis::PROVEN).unwrap();
    assert!(
        local
            .iter()
            .all(|r| r.balance.is_none() && r.date_order_blank)
    );
}

#[test]
fn cleared_is_not_zero() {
    let mut rows = [
        published(1, "2025-12-31T00:00:00Z", 10, 10),
        published(2, "2026-01-01T00:00:00Z", -10, 0),
    ];
    let january = period("2026-01-01", "2026-01-01");
    let selected = select_rows(&rows, january, BalanceBasis::PROVEN).unwrap();
    assert_eq!(selected[0].balance, Some(sats(0)));
    for index in 0..rows.len() {
        rows[index].closing_balance = None;
        let basis = BalanceBasis::from_ledger(&rows);
        assert!(basis.unavailable && !basis.lagging && !basis.incomplete);
        let selected = select_rows(&rows, january, BalanceBasis::PROVEN).unwrap();
        assert_eq!(selected[0].balance, None);
        assert!(!selected[0].date_order_blank);
    }
}

#[test]
fn pending_at_midnight() {
    let mut rows = [
        published(4, "2025-12-31T19:00:00Z", 1, 1),
        published(3, "2025-12-31T23:00:00Z", 1, 2),
        published(2, "2025-12-31T22:59:59Z", 1, 3),
        published(1, "2025-12-31T18:00:00Z", 1, 4),
        published(5, "2025-12-31T17:00:00Z", 1, 5),
        published(6, "2025-12-31T16:00:00Z", 1, 6),
    ];
    rows[1].first_seen_at = rows[2].first_seen_at;
    for row in &mut rows[1..4] {
        row.status = Pending;
    }
    rows[2].closing_balance = None;
    rows[4].status = Dropped;
    rows[5].status = Failed;
    let december = Selection {
        timezone: "Europe/Amsterdam".parse().unwrap(),
        ..period("2025-12-31", "2025-12-31")
    };
    assert_eq!(
        indices(&select_rows(&rows, december, BalanceBasis::PROVEN).unwrap()),
        [0]
    );
    let include = Selection {
        include_pending: true,
        ..december
    };
    let selected = select_rows(&rows, include, BalanceBasis::PROVEN).unwrap();
    assert_eq!(indices(&selected), [0, 3, 2, 1]);
    assert_eq!(selected[0].balance, Some(sats(1)));
    assert!(
        selected[1..]
            .iter()
            .all(|r| r.balance.is_none() && !r.date_order_blank)
    );
    assert_eq!(selected[3].timestamp.timestamp(), rows[1].first_seen_at);
    rows[1].status = Confirmed;
    rows[1].block_height = Some(7);
    assert_eq!(
        indices(&select_rows(&rows, include, BalanceBasis::PROVEN).unwrap()),
        [0, 3, 2]
    );
    let january = Selection {
        timezone: december.timezone,
        ..period("2026-01-01", "2026-01-01")
    };
    assert_eq!(
        indices(&select_rows(&rows, january, BalanceBasis::PROVEN).unwrap()),
        [1]
    );
}

#[test]
fn local_day_boundaries() {
    for (from, to, start, end) in [
        (
            "2024-02-29",
            "2024-02-29",
            "2024-02-28T23:00:00Z",
            "2024-02-29T23:00:00Z",
        ),
        (
            "2024-01-01",
            "2024-12-31",
            "2023-12-31T23:00:00Z",
            "2024-12-31T23:00:00Z",
        ),
        (
            "2025-04-06",
            "2026-04-05",
            "2025-04-05T22:00:00Z",
            "2026-04-05T22:00:00Z",
        ),
        (
            "2026-03-29",
            "2026-03-29",
            "2026-03-28T23:00:00Z",
            "2026-03-29T22:00:00Z",
        ),
        (
            "2026-10-25",
            "2026-10-25",
            "2026-10-24T22:00:00Z",
            "2026-10-25T23:00:00Z",
        ),
    ] {
        let before = |at: &str| {
            (at.parse::<jiff::Timestamp>().unwrap() - jiff::SignedDuration::from_nanos(1))
                .to_string()
        };
        let rows = [
            published(1, &before(start), 1, 1),
            published(2, start, 1, 2),
            published(3, &before(end), 1, 3),
            published(4, end, 1, 4),
        ];
        let selection = Selection {
            timezone: "Europe/Amsterdam".parse().unwrap(),
            ..period(from, to)
        };
        let selected = select_rows(&rows, selection, BalanceBasis::PROVEN).unwrap();
        assert_eq!(indices(&selected), [1, 2]);
        assert_eq!(selected[0].balance, Some(sats(2)));
        assert_eq!(selected[1].timestamp.timestamp(), rows[2].occurred_at);
    }
}

#[test]
fn same_block_zero_opening_and_continuity() {
    let at = "2026-01-01T10:00:00Z";
    let later = period("2027-01-01", "2027-12-31");
    for (receive, spend) in [(1, 2), (2, 1)] {
        let mut rows = [
            published(spend, at, -100000, 0),
            published(receive, at, 100000, 100000),
        ];
        rows[0].block_height = rows[1].block_height;
        let selected = select_rows(&rows, ALL, BalanceBasis::PROVEN).unwrap();
        assert_eq!(indices(&selected), [1, 0]);
        assert_eq!(selected[0].balance, Some(sats(100000)));
        assert_eq!(selected[1].balance, Some(sats(0)));
        assert!(
            select_rows(&rows, later, BalanceBasis::PROVEN)
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            select_rows(&rows[..1], later, BalanceBasis::PROVEN),
            Err(CsvError::InvalidData)
        ));
    }
    // Both branches from zero are reachable, but cannot form a continuous chain.
    let mut broken = [published(1, at, 1, 1), published(2, at, 2, 2)];
    broken[1].block_height = Some(1);
    assert!(matches!(
        select_rows(&broken, later, BalanceBasis::PROVEN),
        Err(CsvError::InvalidData)
    ));
}

#[test]
fn unproven_history_orders_by_height_then_txid() {
    let mut rows = [
        published(1, "2026-01-01T00:00:00Z", 5, 6),
        published(4, "2026-01-01T00:00:00Z", 5, 8),
        published(3, "2026-01-02T00:00:00Z", 5, 9),
        published(2, "2026-01-03T00:00:00Z", 5, 10),
    ];
    rows[0].block_height = None;
    rows[1].block_height = Some(3);
    for basis in [
        BalanceBasis {
            incomplete: true,
            ..BalanceBasis::PROVEN
        },
        BalanceBasis {
            lagging: true,
            ..BalanceBasis::PROVEN
        },
        BalanceBasis {
            unavailable: true,
            ..BalanceBasis::PROVEN
        },
    ] {
        let selected = select_rows(&rows, ALL, basis).unwrap();
        assert_eq!(indices(&selected), [3, 2, 1, 0]);
        assert!(
            selected
                .iter()
                .all(|r| r.balance.is_none() && !r.date_order_blank)
        );
    }
}

fn confirmed_csv(rows: &[PublishedRow], selection: Selection) -> String {
    let selected = select_rows(rows, selection, BalanceBasis::PROVEN).unwrap();
    let statements = selected.into_iter().map(|selected| {
        let row = &rows[selected.index];
        assert_eq!(row.status, Confirmed);
        assert!(row.from_addresses.is_empty() && row.to_addresses.is_empty());
        StatementRow {
            timestamp: selected.timestamp,
            txid: row.txid.clone(),
            status: StatementStatus::Confirmed {
                block_height: row.block_height.map(|h| h.try_into().unwrap()),
                block_hash: None,
                balance: selected.balance,
            },
            direction: row.direction,
            network: Network::Mainnet,
            account_id: "01JGFJJZ00DQJQJWQGJ8NDZSM6".parse().unwrap(),
            account_label: None,
            wallet_label: None,
            amount: row.balance_delta,
            amount_excluding_fee: None,
            fee: None,
            network_fee: None,
            owned_input_total: None,
            owned_output_total: None,
            fiat_currency: None,
            fiat: None,
            address_detail: AddressDetail::Partial,
            inputs: vec![],
            outputs: vec![],
        }
    });
    write_csv(statements, usize::MAX).unwrap()
}

fn run_hledger_csv(csv: &str, args: &[&str]) -> std::process::Output {
    let guide = include_str!("../../../docs/user/bitcoin-transaction-csv.md");
    let rules = guide
        .split_once("## Check balances with hledger")
        .expect("hledger section in the CSV guide")
        .1
        .split_once("```text")
        .expect("documented CSV rules")
        .1
        .split_once("```")
        .expect("end of CSV rules")
        .0;
    let dir = std::env::temp_dir().join(format!("bitgarth-csv-{}", ulid::Ulid::new()));
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("savings.rules"), rules.trim_start()).unwrap();
    std::fs::write(dir.join("savings.csv"), csv).unwrap();
    let output = std::process::Command::new("hledger")
        .current_dir(&dir)
        .args(["--no-conf", "--rules=savings.rules", "-f", "savings.csv"])
        .args(args)
        .output();
    std::fs::remove_dir_all(dir).unwrap();
    output.expect("hledger must be installed for CSV tests")
}

fn assert_hledger_balances(csv: &str) {
    let output = run_hledger_csv(csv, &["check", "assertions"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn hledger_checks_confirmed_savings_balances_and_codes() {
    let rows = savings_rows();
    let txids: Vec<_> = rows[..4].iter().map(|row| row.txid.clone()).collect();
    let csv = write_csv(rows.into_iter().take(4), usize::MAX).unwrap();
    assert_hledger_balances(&csv);
    let printed = run_hledger_csv(&csv, &["print"]);
    assert!(
        printed.status.success(),
        "{}",
        String::from_utf8_lossy(&printed.stderr)
    );
    let journal = String::from_utf8(printed.stdout).unwrap();
    let assertions: Vec<_> = journal
        .lines()
        .filter_map(|line| line.split_once(" = ").map(|(_, balance)| balance))
        .collect();
    assert_eq!(assertions.len(), 4);
    for (index, expected) in ["0.00310500", "0.00210000", "0.00209500", "0.00159500"]
        .iter()
        .enumerate()
    {
        assert!(journal.contains(&format!("({})", txids[index].as_str())));
        assert!(assertions[index].contains(expected) && assertions[index].contains("BTC"));
    }

    let corrupted = csv.replacen(",0.00210000,", ",0.00210001,", 1);
    assert_ne!(csv, corrupted);
    let rejected = run_hledger_csv(&corrupted, &["check", "assertions"]);
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .to_lowercase()
            .contains("balance assertion")
    );
}

#[test]
fn hledger_checks_cross_year_inversions_in_full_and_joined_exports() {
    let rows = cross_year_rows();
    let yearly = |year| {
        confirmed_csv(
            &rows,
            Selection {
                range: calendar_year_range(year),
                ..ALL
            },
        )
    };
    let first = yearly(2025);
    let second = yearly(2026);
    assert_hledger_balances(&confirmed_csv(&rows, ALL));
    assert_hledger_balances(&first);
    // The second year's balances depend on the first year's movements.
    let joined = first
        + second
            .strip_prefix(crate::backend::TRANSACTION_CSV_HEADER)
            .unwrap();
    assert_hledger_balances(&joined);
}

#[test]
fn local_timestamps_round_trip_across_dst() {
    let rows = [
        published(1, "2026-03-29T00:59:59.999999999Z", 1, 1),
        published(2, "2026-03-29T01:00:00Z", 1, 2),
        published(3, "2026-10-25T00:30:00Z", 1, 3),
        published(4, "2026-10-25T01:30:00Z", 1, 4),
    ];
    let csv = confirmed_csv(
        &rows,
        Selection {
            timezone: "Europe/Amsterdam".parse().unwrap(),
            ..ALL
        },
    );
    let expected = [
        "2026-03-29T01:59:59.999999999+01:00",
        "2026-03-29T03:00:00+02:00",
        "2026-10-25T02:30:00+02:00",
        "2026-10-25T02:30:00+01:00",
    ];
    assert_eq!(csv.lines().count(), 5);
    for ((line, row), local) in csv.lines().skip(1).zip(rows).zip(expected) {
        let mut fields = line.split(',');
        assert_eq!(fields.next().unwrap(), &local[..10]);
        let timestamp = fields.nth(10).unwrap();
        assert_eq!(timestamp, local);
        assert_eq!(
            timestamp.parse::<jiff::Timestamp>().unwrap(),
            row.occurred_at
        );
    }
}
