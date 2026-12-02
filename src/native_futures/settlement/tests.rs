use super::*;

fn receipt() -> Receipt {
    Receipt {
        source_id: "ctp_test".into(),
        trading_day: "20261120".into(),
        currency: "CNY".into(),
        sha256: "b".repeat(64),
        queried_us: 1_796_000_000_000_000,
        amounts: Amounts {
            opening: 500000,
            closing: 503699,
            equity: 503699,
            net_cash: 4000,
            close_pnl: 0,
            position_pnl: 0,
            commission: 301,
            margin: 0,
            available: 503699,
        },
        transfers: vec![
            Transfer {
                kind: Kind::Interest,
                deposit: 1000,
                withdrawal: 0,
            },
            Transfer {
                kind: Kind::Capital,
                deposit: 3000,
                withdrawal: 0,
            },
        ],
        fees: vec![Fee {
            venue: "CZCE".into(),
            symbol: "TA701".into(),
            trade_id: "202611200000000123".into(),
            side: Side::Sell,
            offset: Offset::CloseYesterday,
            price: 100.5,
            lots: 2,
            fee: 301,
        }],
    }
}

fn fill() -> Fill {
    Fill {
        key_us: 1,
        received_us: 1,
        source_id: "ctp_test".into(),
        trading_day: "20261120".into(),
        venue: "CZCE".into(),
        symbol: "TA701".into(),
        trade_id: " 000123".into(),
        side: Side::Sell,
        offset: Offset::Close,
        price: 100.5,
        lots: 2,
        commission_cny: Some(30.),
        archived_fee_rate: None,
        provisional_commission_cny: None,
    }
}

#[test]
fn archived_income_stops_at_the_selected_day_and_distinguishes_zero_from_absence() {
    let mut second = receipt();
    second.trading_day = "20261123".into();
    second.transfers[0].kind = Kind::FeeRebate;
    let rows = [receipt(), second];
    assert!(archived_income(&rows, Some("20261119")).is_none());
    let first = archived_income(&rows, Some("20261122")).unwrap();
    assert_eq!((first.interest_cny, first.fee_rebate_cny), (10., 0.));
    assert_eq!(first.through_day, "20261120");
    let latest = archived_income(&rows, None).unwrap();
    assert_eq!((latest.interest_cny, latest.fee_rebate_cny), (10., 10.));
}

#[test]
fn income_excludes_cash_contributions_and_unidentified_transfers_stay_unknown() {
    let mut r = receipt();
    r.validate("ctp_test", "20261120").unwrap();
    assert_eq!(r.income(), 1000);
    assert_eq!(r.profit(), Some(6.99));
    r.transfers[1].kind = Kind::Unclassified;
    assert!(r.profit().is_none());
    r.amounts.closing += 1;
    assert!(r.validate("ctp_test", "20261120").is_err());
}

#[test]
fn fees_match_exchange_identity_and_preserve_existing_strategy_shares() {
    let rows = [receipt()];
    let evidence = Evidence::new(&rows);
    let mut f = fill();
    Evidence::new(&[]).apply(&mut f, false).unwrap();
    assert_eq!(f.commission_cny, None);
    assert_eq!(f.provisional_commission_cny, Some(30.));
    evidence.apply(&mut f, false).unwrap();
    assert_eq!(f.provisional_commission_cny, None);
    assert_eq!(f.commission_cny, Some(3.01));
    f.lots = 1;
    assert!(evidence.apply(&mut f, false).is_err());
    evidence.apply(&mut f, true).unwrap();
    assert_eq!(f.commission_cny, Some(1.505));
    f.price += 0.01;
    assert!(evidence.apply(&mut f, true).is_err());
    f.price = 100.5;
    f.trade_id = "202611210000000123".into();
    assert!(evidence.apply(&mut f, true).is_err());
}

#[test]
fn completed_day_requires_both_sides_of_reconciliation() {
    let rows = [receipt()];
    let at = rows[0].posting_us().unwrap();
    assert!(verify_closed_days(&rows, &[], "20261119", at).is_err());
    verify_closed_days(&rows, &[], "20261120", at).unwrap();
    verify_closed_days(&rows, &[], "20261119", at - 1).unwrap();
    verify_closed_days(&rows, &[fill()], "20261119", at).unwrap();
    assert!(verify_closed_days(&rows, &[fill(), fill()], "20261119", at).is_err());
    let mut changed = fill();
    changed.lots += 1;
    assert!(verify_closed_days(&rows, &[changed], "20261119", at).is_err());
}
