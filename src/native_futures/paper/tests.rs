use super::*;

const T0: i64 = 1_794_999_960_000_000; // a minute-aligned UTC instant

fn fee(per_lot: f64) -> reference::Fee {
    reference::Fee {
        per_lot,
        notional_rate: 0.0,
    }
}

fn settings(execution: Execution) -> Settings {
    Settings {
        execution,
        groups: BTreeMap::new(),
        fees: OffsetFees {
            open: fee(1.0),
            close_today: fee(3.0),
            close_yesterday: fee(2.0),
        },
        product_fees: BTreeMap::new(),
    }
}

/// Always-open session and one reference per minute end.
fn prices(minutes: &[(i64, u32, f64, f64, f64)]) -> MarketPrices {
    let mut market = MarketPrices {
        multiplier: 10.0,
        sessions: vec![(0, 86_399)],
        ..Default::default()
    };
    for &(end, day, twap, vwap, lots) in minutes {
        market.closes.insert(end, vwap);
        market.references.insert(
            end,
            super::super::nav::ReferenceMinute {
                trading_day: day,
                twap: Some(twap),
                vwap: Some(vwap),
                volume_lots: lots,
                turnover_cny: vwap * lots * 10.0,
            },
        );
    }
    market
}

fn event(at: i64, day: u32, targets: &[(&str, i64)]) -> Event {
    let mut strategies = netting::Strategies::new();
    for (strategy, lots) in targets {
        strategies
            .entry((*strategy).into())
            .or_default()
            .insert("SHFE:rb2701".into(), *lots);
    }
    Event {
        accepted_us: at,
        trading_day: Some(day),
        strategies,
        retired: None,
    }
}

fn rb() -> Market {
    ("SHFE".into(), "rb2701".into())
}

#[test]
fn settings_validate_windows_and_product_keys() {
    let mut paper = settings(Execution {
        model: Model::Twap,
        minutes: 5,
    });
    paper.validate().unwrap();
    paper.groups.insert(
        "cn-01".into(),
        Execution {
            model: Model::Vwap,
            minutes: 61,
        },
    );
    assert!(paper.validate().is_err());
    paper.groups.clear();
    paper.product_fees.insert("RB".into(), paper.fees.clone());
    assert!(paper.validate().is_err());
    paper.product_fees.clear();
    paper.product_fees.insert("rb".into(), paper.fees.clone());
    paper.validate().unwrap();
    assert_eq!(paper.fees("rb2701").open.per_lot, 1.0);
}

#[test]
fn strategies_execute_independently_at_window_twap_and_vwap() -> Result<()> {
    // Target accepted mid-minute: the window starts at the next full minute.
    let minutes = [
        (T0 + 2 * MINUTE_US, 20261119, 99.0, 100.0, 1.0),
        (T0 + 3 * MINUTE_US, 20261119, 99.0, 110.0, 3.0),
    ];
    let quotes = BTreeMap::from([(rb(), prices(&minutes))]);
    let mut paper = settings(Execution {
        model: Model::Twap,
        minutes: 2,
    });
    paper.groups.insert(
        "vwap".into(),
        Execution {
            model: Model::Vwap,
            minutes: 2,
        },
    );
    let groups = BTreeMap::from([
        ("a".to_owned(), "twap".to_owned()),
        ("b".to_owned(), "vwap".to_owned()),
    ]);
    // Opposite targets are not netted: each strategy trades and pays fees.
    let events = [event(T0 + 30_000_000, 20261119, &[("a", 2), ("b", -2)])];
    let moves = simulate(
        "paper",
        &paper,
        &groups,
        &events,
        &quotes,
        T0 + 10 * MINUTE_US,
    )?;
    assert_eq!(moves.len(), 2);
    let a = moves.iter().find(|m| m.strategy == "a").unwrap();
    let b = moves.iter().find(|m| m.strategy == "b").unwrap();
    assert_eq!(a.at, T0 + 3 * MINUTE_US);
    assert_eq!((a.lots, a.price), (2, 105.0));
    assert_eq!((b.lots, b.price), (-2, 107.5));
    assert_eq!(a.fill.offset, Offset::Open);
    assert_eq!(b.fill.side, Side::Sell);
    assert_eq!(a.fill.archived_fee_rate.as_ref().unwrap().per_lot, 1.0);
    // The window is pending until its last minute closes.
    assert!(
        simulate(
            "paper",
            &paper,
            &groups,
            &events,
            &quotes,
            T0 + 2 * MINUTE_US
        )?
        .is_empty()
    );
    Ok(())
}

#[test]
fn reversal_closes_yesterday_then_today_before_opening() -> Result<()> {
    let minutes = [
        (T0 + MINUTE_US, 20261119, 100.0, 100.0, 1.0),
        (T0 + 11 * MINUTE_US, 20261120, 101.0, 101.0, 1.0),
        (T0 + 21 * MINUTE_US, 20261120, 102.0, 102.0, 1.0),
    ];
    let quotes = BTreeMap::from([(rb(), prices(&minutes))]);
    let paper = settings(Execution {
        model: Model::Vwap,
        minutes: 1,
    });
    let events = [
        event(T0, 20261119, &[("a", 2)]),
        event(T0 + 10 * MINUTE_US, 20261120, &[("a", 3)]),
        event(T0 + 20 * MINUTE_US, 20261120, &[("a", -1)]),
    ];
    let moves = simulate(
        "paper",
        &paper,
        &BTreeMap::new(),
        &events,
        &quotes,
        T0 + 30 * MINUTE_US,
    )?;
    let legs: Vec<_> = moves
        .iter()
        .map(|m| (m.fill.offset, m.lots, m.fill.trading_day.as_str()))
        .collect();
    assert_eq!(
        legs,
        [
            (Offset::Open, 2, "20261119"),
            (Offset::Open, 1, "20261120"),
            (Offset::CloseYesterday, -2, "20261120"),
            (Offset::CloseToday, -1, "20261120"),
            (Offset::Open, -1, "20261120"),
        ]
    );
    Ok(())
}

#[test]
fn a_window_without_volume_has_no_price() {
    let minutes = [
        (T0 + MINUTE_US, 20261119, 100.0, 100.0, 0.0),
        (T0 + 2 * MINUTE_US, 20261119, 100.0, 100.0, 0.0),
    ];
    let quotes = BTreeMap::from([(rb(), prices(&minutes))]);
    let paper = settings(Execution {
        model: Model::Twap,
        minutes: 2,
    });
    let events = [event(T0, 20261119, &[("a", 1)])];
    assert!(
        simulate(
            "paper",
            &paper,
            &BTreeMap::new(),
            &events,
            &quotes,
            T0 + 5 * MINUTE_US
        )
        .is_err()
    );
}

#[test]
fn paper_sources_have_settings_and_no_execution_store() {
    let tmp = tempfile::tempdir().unwrap();
    let base = format!(
        "mode = 'cn_futures'\nsecondary_root = '{}'\n",
        tmp.path().join("secondary").display()
    );
    let paper = "[[sources]]\nid = 'cn_paper01'\naccount = '模拟'\nadapter = 'paper'\n\
        [sources.paper]\nexecution = { model = 'twap', minutes = 5 }\n\
        groups = { cn-01 = { model = 'vwap', minutes = 15 } }\n\
        [sources.paper.fees]\nopen = { per_lot = 1.0, notional_rate = 0.0 }\n\
        close_today = { per_lot = 0.0, notional_rate = 0.0001 }\n\
        close_yesterday = { per_lot = 1.0, notional_rate = 0.0 }\n";
    let config: super::super::config::Config = toml::from_str(&format!("{base}{paper}")).unwrap();
    config.validate().unwrap();
    let source = &config.sources[0];
    assert!(source.is_paper());
    let settings = source.paper.as_ref().unwrap();
    assert_eq!(settings.execution(Some("cn-01")).minutes, 15);
    assert_eq!(settings.execution(Some("other")).model, Model::Twap);
    assert!(
        super::super::reader::with_db(
            &crate::rocks_source::ReaderPool::new(&tmp.path().join("secondary"), &[]).unwrap(),
            source,
            |_| Ok(())
        )
        .is_err()
    );
    for invalid in [
        paper.replace(
            "adapter = 'paper'\n",
            "adapter = 'paper'\nrocksdb_path = '/srv/x'\n",
        ),
        paper.replace("adapter = 'paper'", "adapter = 'ctp'"),
        "[[sources]]\nid = 'cn_paper01'\naccount = '模拟'\nadapter = 'paper'\n".into(),
        format!("exec_plan_readers = {{ cn_paper01 = 'PLAN_TOKEN' }}\n{paper}"),
    ] {
        let config: super::super::config::Config =
            toml::from_str(&format!("{base}{invalid}")).unwrap();
        assert!(config.validate().is_err(), "{invalid}");
    }
}

#[test]
fn windows_use_published_minutes_across_weekends() -> Result<()> {
    // Friday 16:30 decision; the next published minute is Monday's first.
    let friday = T0;
    let monday = T0 + 3 * 86_400 * 1_000_000 + 16 * 3600 * 1_000_000;
    let minutes = [
        (monday + MINUTE_US, 20261214, 100.0, 100.0, 1.0),
        (monday + 2 * MINUTE_US, 20261214, 102.0, 102.0, 1.0),
    ];
    let quotes = BTreeMap::from([(rb(), prices(&minutes))]);
    let paper = settings(Execution {
        model: Model::Twap,
        minutes: 2,
    });
    let events = [event(friday, 20261214, &[("a", 1)])];
    let moves = simulate(
        "paper",
        &paper,
        &BTreeMap::new(),
        &events,
        &quotes,
        monday + 10 * MINUTE_US,
    )?;
    assert_eq!(
        (moves[0].at, moves[0].price),
        (monday + 2 * MINUTE_US, 101.0)
    );
    Ok(())
}
