use super::serve::{Marks, joined, timeline};
use super::*;

const T0: i64 = 1_792_100_000_000_000;
const MINUTE: i64 = 60_000_000;

/// (minute, symbol, side, price, quantity, strategy, taker)
type Fill = (i64, &'static str, u8, f64, f64, &'static str, bool);

fn payload((minute, symbol, side, price, quantity, strategy, taker): Fill) -> Vec<u8> {
    let ts = T0 + minute * MINUTE;
    let owner = format!("batch_exec:{strategy}");
    let mut row = ts.to_le_bytes().to_vec();
    row.extend((symbol.len() as u16).to_le_bytes());
    row.extend(symbol.as_bytes());
    for value in [ts, ts, ts, ts, ts, ts, ts] {
        row.extend(value.to_le_bytes());
    }
    row.extend([1, 1, side]);
    for value in [price, 0.0, 5.0, quantity] {
        row.extend(value.to_le_bytes());
    }
    row.push(3);
    row.extend((owner.len() as u32).to_le_bytes());
    row.extend(owner.as_bytes());
    row.extend(0_u16.to_le_bytes());
    row.extend([0; 83]);
    row.push(if taker { 2 } else { 1 });
    row
}

fn write_store(path: &Path, fills: &[Fill]) {
    let mut options = Options::default();
    options.create_if_missing(true);
    options.create_missing_column_families(true);
    let db = DB::open_cf(&options, path, ["default", UNIFORM_ORDERS_CF]).unwrap();
    let cf = db.cf_handle(UNIFORM_ORDERS_CF).unwrap();
    for fill in fills {
        let key = format!("{:020}", T0 + fill.0 * MINUTE);
        db.put_cf(cf, key, payload(*fill)).unwrap();
    }
}

const FILLS: [Fill; 7] = [
    (5, "BTCUSDC", 1, 100.0, 0.0, "a", false), // order lifecycle row only
    (10, "BTCUSDC", 1, 100.0, 2.0, "a", false),
    (20, "BTCUSDC", 2, 104.0, 3.0, "b", true),
    (25, "ETHUSDC", 1, 10.0, 0.0, "b", false),
    (30, "ETHUSDC", 2, 11.0, 4.0, "system_position_close", true),
    (90, "BTCUSDC", 2, 99.0, 1.0, "a", true),
    (95, "BTCUSDC", 2, 99.0, 0.0, "a", true),
];

fn meta(exported_at_us: i64) -> Meta {
    Meta {
        format: FORMAT.into(),
        source_id: "acct_1".into(),
        account: "账户".into(),
        venue: "binance-futures".into(),
        db_identity: "db".into(),
        uniform_revision: 3,
        exported_at_us,
        maker_fee_rate: 0.0001,
        taker_fee_rate: 0.0003,
        quote_fee_rates: BTreeMap::new(),
        snapshot_ts_us: Some(T0),
        opening: vec![Opening {
            symbol: "ETHUSDC".into(),
            venue_code: 1,
            quantity: 4.0,
            reference_price: Some(9.0),
        }],
        strategy_opening: None,
        allocations: Vec::new(),
        exact: String::new(),
    }
}

fn write_marks(root: &Path) {
    for (symbol, base) in [("BTCUSDC", 100.0), ("ETHUSDC", 10.0)] {
        fs::create_dir_all(root.join(symbol)).unwrap();
        for day in T0 / 86_400_000_000 - 1..=T0 / 86_400_000_000 + 1 {
            let bytes: Vec<u8> = (0..1440)
                .flat_map(|minute| (base + minute as f64 / 1000.0).to_le_bytes())
                .collect();
            fs::write(root.join(symbol).join(format!("{day}.f64")), bytes).unwrap();
        }
    }
}

fn write_rates(root: &Path, symbol: &str, through: i64, rows: &[(i64, f64, Option<f64>)]) {
    fs::create_dir_all(root).unwrap();
    let from = rows.first().map_or(T0, |row| row.0) / 1000;
    let rows: Vec<_> = rows.iter().map(|r| (r.0 / 1000 + 3, r.1, r.2)).collect();
    let file = serde_json::json!({ "from_ms": from, "through_ms": through / 1000, "rows": rows });
    fs::write(root.join(format!("{symbol}.json")), file.to_string()).unwrap();
}

fn rows(collected: &Collected) -> Vec<(Vec<u8>, Vec<u8>)> {
    let lines = BufReader::new(MultiGzDecoder::new(collected.fills.as_slice())).lines();
    lines
        .map(|line| match serde_json::from_str(&line.unwrap()).unwrap() {
            Line::Fill(key, value) => (B64.decode(key).unwrap(), B64.decode(value).unwrap()),
            _ => panic!("not a fill"),
        })
        .collect()
}

fn exported(store: &Path, exported_at_us: i64) -> Vec<u8> {
    exported_after(store, exported_at_us, None)
}

fn exported_after(store: &Path, exported_at_us: i64, held: Option<&Held>) -> Vec<u8> {
    let collected = collect(store, held).unwrap();
    let mut bytes = Vec::new();
    write_export(&meta(exported_at_us), &collected, &mut bytes).unwrap();
    bytes
}

#[test]
fn fills_only_replica_reproduces_the_complete_store_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    write_store(&live, &FILLS);
    let data = dir.path().join("data");
    let account = import(&data, exported(&live, T0 + 100 * MINUTE).as_slice()).unwrap();
    assert_eq!((account.totals.scanned_rows, account.totals.fills), (7, 4));
    assert_eq!(account.totals.fills_without_role, 0);
    let replica = current(&data, "acct_1").unwrap().unwrap();
    // The same account over the untouched store, lifecycle rows included.
    let complete = dir.path().join("complete");
    fs::create_dir(&complete).unwrap();
    fs::copy(replica.join("account.json"), complete.join("account.json")).unwrap();
    fs::rename(&live, complete.join("persist_manager")).unwrap();
    write_marks(&dir.path().join("marks"));
    let marks = Marks::new(dir.path().join("marks"));
    let view = |generation: &Path, start: Option<i64>| {
        let (_, cache) = load(generation).unwrap();
        let end = T0 + 99 * MINUTE;
        serde_json::to_value(timeline(&cache, &marks, &account, start, end, false).unwrap())
            .unwrap()
    };
    for start in [None, Some(T0 + 15 * MINUTE)] {
        let offline = view(&replica, start);
        assert_eq!(offline, view(&complete, start));
        assert!(
            offline["summary"]["nav_change_after_fee_quote"]
                .as_f64()
                .unwrap()
                != 0.0
        );
    }
    // Opening 4 ETH at 9 closed at 11, whichever strategy label closed it.
    let all = view(&replica, None);
    let eth = all["symbols"].as_array().unwrap().iter();
    let eth = eth.clone().find(|row| row["name"] == "ETHUSDC").unwrap();
    let realized = eth["summary"]["realized_pnl_before_fee_quote"].as_f64();
    assert_eq!(realized, Some(8.0));
}

#[test]
fn damaged_stale_or_shrunken_exports_never_replace_the_current_account() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    write_store(&live, &FILLS);
    let data = dir.path().join("data");
    let good = exported(&live, T0 + 200 * MINUTE);
    import(&data, good.as_slice()).unwrap();
    let before = current(&data, "acct_1").unwrap();
    assert!(import(&data, &good[..good.len() / 2]).is_err());
    assert!(import(&data, good.as_slice()).is_err());
    let small = dir.path().join("small");
    write_store(&small, &FILLS[..3]);
    assert!(import(&data, exported(&small, T0 + 300 * MINUTE).as_slice()).is_err());
    // Rows that do not match the recorded checksum.
    let mut collected = collect(&live, None).unwrap();
    let mut altered = rows(&collected);
    altered[0].1 = payload((10, "BTCUSDC", 1, 100.0, 9.0, "a", false));
    let mut spool = Spool::new();
    for (key, value) in &altered {
        spool.add(key, value).unwrap();
    }
    collected.fills = spool.0.finish().unwrap();
    let mut altered = Vec::new();
    write_export(&meta(T0 + 400 * MINUTE), &collected, &mut altered).unwrap();
    assert!(import(&data, altered.as_slice()).is_err());
    assert_eq!(current(&data, "acct_1").unwrap(), before);
    for minute in 500..505 {
        import(&data, exported(&live, T0 + minute * MINUTE).as_slice()).unwrap();
    }
    let kept = fs::read_dir(data.join("accounts/acct_1")).unwrap();
    let kept = kept.filter(|e| {
        e.as_ref()
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("gen-")
    });
    assert_eq!(kept.count(), KEEP_GENERATIONS);
}

#[test]
fn parallel_pieces_equal_one_sequential_replay() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    let days = 40;
    let mut seed = 7_u64;
    let mut random = |n: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) % n
    };
    let owners = ["a", "b", "system_position_close"];
    let fills: Vec<Fill> = (0..days * 1440)
        .step_by(37)
        .map(|minute| {
            // ETH stops trading, SOL starts late: series missing from some pieces.
            let symbol = match minute / 1440 {
                0..=9 => ["BTCUSDC", "ETHUSDC"][random(2) as usize],
                10..=24 => "BTCUSDC",
                _ => ["BTCUSDC", "SOLUSDC"][random(2) as usize],
            };
            let price = 90.0 + random(2_000) as f64 / 100.0;
            let quantity = 1.0 + random(5) as f64;
            let (side, owner) = (1 + random(2) as u8, owners[random(3) as usize]);
            (minute, symbol, side, price, quantity, owner, random(2) == 0)
        })
        .collect();
    write_store(&live, &fills);
    let data = dir.path().join("data");
    let exported_at = T0 + (days * 1440 + 100) * MINUTE;
    import(&data, exported(&live, exported_at).as_slice()).unwrap();
    let (_, cache) = load(&current(&data, "acct_1").unwrap().unwrap()).unwrap();
    let price = |symbol: &str, _: i16, open: i64| {
        let minute = open / MINUTE;
        Ok(Some(
            90.0 + symbol.len() as f64 + (minute * 7_919 % 1_999) as f64 / 100.0,
        ))
    };
    let close = |a: nav::NavTotals, b: nav::NavTotals| {
        let (a, b) = (
            serde_json::to_value(a).unwrap(),
            serde_json::to_value(b).unwrap(),
        );
        for (key, value) in a.as_object().unwrap() {
            let (x, y) = (value.as_f64().unwrap(), b[key].as_f64().unwrap());
            assert!((x - y).abs() < 1e-6, "{key}: {x} {y}");
        }
    };
    let same = |a: &[nav::NavTimelinePoint], b: &[nav::NavTimelinePoint]| {
        assert_eq!(a.len(), b.len());
        for (a, b) in a.iter().zip(b) {
            assert_eq!(a.ts_us, b.ts_us);
            assert_eq!(a.gross_position_value_quote, b.gross_position_value_quote);
            close(a.totals, b.totals);
        }
    };
    let last = T0 + days * 1440 * MINUTE;
    let mut complete = 0;
    for (start, end, tick, max) in [
        (None, last + 5 * MINUTE, 60, 800),
        (None, T0 + 30 * 1440 * MINUTE, 60, 800),
        (Some(T0 + 1_234 * MINUTE), last - 77 * MINUTE, 60, 800),
        (Some(last - 7 * 1440 * MINUTE), last, 15, 800),
        (None, last, 60, 200),
    ] {
        let request = nav::NavTimelineRequest {
            start_ts_us: start,
            end_ts_us: end,
            selected_source_ids: vec!["acct_1".into()],
            selected_symbols: Vec::new(),
            max_points: max,
            tick_interval_us: Some(tick * MINUTE),
        };
        let one = cache
            .rebuild_from_minute_reader(request.clone(), true, price)
            .unwrap();
        let many = cache
            .rebuild_from_minute_reader_parallel(request, true, || price)
            .unwrap();
        assert_eq!(
            (one.start_ts_us, one.end_ts_us, one.sampled),
            (many.start_ts_us, many.end_ts_us, many.sampled)
        );
        assert_eq!(one.available_symbols, many.available_symbols);
        assert_eq!(one.available_strategies, many.available_strategies);
        close(one.summary, many.summary);
        close(one.cta_summary, many.cta_summary);
        assert_eq!(one.symbols.len(), many.symbols.len());
        for (a, b) in one.symbols.iter().zip(&many.symbols) {
            assert_eq!(a.symbol, b.symbol);
            close(a.totals, b.totals);
        }
        for (a, b) in one.strategy_points.iter().zip(&many.strategy_points) {
            assert_eq!((&a.strategy, a.symbol_count), (&b.strategy, b.symbol_count));
            close(a.summary, b.summary);
        }
        // Rounding may pick another point among equal extremes once sampled.
        if one.sampled {
            continue;
        }
        complete += 1;
        same(&one.points, &many.points);
        for (a, b) in one.symbol_points.iter().zip(&many.symbol_points) {
            same(&a.points, &b.points);
        }
        for (a, b) in one.strategy_points.iter().zip(&many.strategy_points) {
            same(&a.points, &b.points);
        }
    }
    assert_eq!(complete, 2);
}

#[test]
fn funding_uses_the_position_before_each_settlement_and_joins_across_the_snapshot() {
    const HOUR: i64 = 60 * MINUTE;
    let hour = T0 / HOUR * HOUR;
    let at = |ts: i64| (ts - T0) / MINUTE;
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    // 2 BTC by "a", then "b" sells 3; both before the second settlement.
    write_store(
        &live,
        &[
            (at(hour + HOUR) - 9, "BTCUSDC", 1, 100.0, 2.0, "a", false),
            (at(hour + 2 * HOUR) - 9, "BTCUSDC", 2, 104.0, 3.0, "b", true),
            (at(hour + 3 * HOUR) - 9, "ETHUSDC", 1, 10.0, 1.0, "a", true),
        ],
    );
    let data = dir.path().join("data");
    import(&data, exported(&live, T0 + 400 * MINUTE).as_slice()).unwrap();
    write_marks(&data.join("marks"));
    let marks = Marks::new(data.join("marks"));
    let (account, cache) = load(&current(&data, "acct_1").unwrap().unwrap()).unwrap();
    let end = hour + 4 * HOUR;
    let root = data.join("funding");
    let btc = [
        (hour + HOUR, 0.001, Some(100.0)),
        (hour + 2 * HOUR, 0.002, Some(200.0)),
    ];
    let eth = [
        (hour - HOUR, 0.01, Some(10.0)),
        (hour + HOUR, 0.01, Some(10.0)),
    ];
    write_rates(&root, "BTCUSDC", end, &btc);
    write_rates(&root, "ETHUSDC", end, &eth);
    let line = timeline(&cache, &marks, &account, None, end, false).unwrap();
    // Paid 2 × 100 × 0.001, received 1 × 200 × 0.002; ETH: the opening 4 pay 0.4.
    let near = |a: f64, b: f64| assert!((a - b).abs() < 1e-12, "{a} {b}");
    near(line.funding, -0.2 + 0.4 - 0.4);
    assert!(line.funding_missing.is_empty());
    near(line.points[0][6], 0.0);
    near(line.points.last().unwrap()[6], line.funding);
    let of = |name: &str| line.strategies.iter().find(|s| s.name == name).unwrap();
    near(of("a").funding, -0.2 - 0.8);
    near(of("b").funding, 1.2);
    near(
        line.strategies.iter().map(|s| s.funding).sum(),
        line.funding,
    );
    near(line.symbols.iter().map(|s| s.funding).sum(), line.funding);
    // Unknown marks, a stale file and an absent file are reported, not guessed.
    write_rates(&root, "BTCUSDC", end, &[btc[0], (btc[1].0, 0.002, None)]);
    write_rates(&root, "ETHUSDC", end - HOUR, &eth);
    let line = timeline(&cache, &marks, &account, None, end, false).unwrap();
    near(line.funding, -0.6);
    assert_eq!(line.funding_missing.len(), 2);
    fs::remove_file(root.join("BTCUSDC.json")).unwrap();
    let line = timeline(&cache, &marks, &account, None, end, false).unwrap();
    near(line.funding, -0.4);
    // Exported history before the snapshot: 1 ETH held, 3 more bought.
    write_rates(&root, "BTCUSDC", end, &btc);
    write_rates(&root, "ETHUSDC", end, &eth);
    let trades = [(at(hour - HOUR) - 9, "ETHUSDC", true, 9.5, 3.0)];
    let start = T0 - 400 * MINUTE;
    history::import(
        &data,
        "acct_1",
        start,
        vec![csv(&trades).as_bytes()],
        |_, _| Ok(Some(8.0)),
    )
    .unwrap();
    let (old, old_cache) = load(&history::dir(&data, "acct_1").unwrap()).unwrap();
    let old = Some((&old, &old_cache));
    let all = joined((&account, &cache), old, &marks, None, end).unwrap();
    near(all.funding, -0.2 - 0.4);
    near(all.points.last().unwrap()[6], all.funding);
    near(all.strategies.iter().map(|s| s.funding).sum(), all.funding);
}

#[test]
fn a_missing_candle_is_an_error_not_a_guess() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    write_store(&live, &FILLS);
    let data = dir.path().join("data");
    import(&data, exported(&live, T0 + 100 * MINUTE).as_slice()).unwrap();
    let (account, cache) = load(&current(&data, "acct_1").unwrap().unwrap()).unwrap();
    let marks = Marks::new(dir.path().join("none"));
    let error = timeline(&cache, &marks, &account, None, T0 + 99 * MINUTE, false);
    assert!(
        error
            .err()
            .unwrap()
            .to_string()
            .contains("missing cached minute")
    );
}

#[test]
fn an_incremental_export_equals_a_full_one_and_falls_back_when_history_changed() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let early = dir.path().join("early");
    write_store(&early, &FILLS[..3]);
    import(&data, exported(&early, T0 + 200 * MINUTE).as_slice()).unwrap();
    let known = held(&data, "acct_1").unwrap().unwrap();
    assert_eq!(known.fills, 2);
    let live = dir.path().join("live");
    write_store(&live, &FILLS);
    let delta = collect(&live, Some(&known)).unwrap();
    assert_eq!((rows(&delta).len(), delta.base.as_ref()), (2, Some(&known)));
    let bytes = exported_after(&live, T0 + 300 * MINUTE, Some(&known));
    let account = import(&data, bytes.as_slice()).unwrap();
    assert_eq!(
        account.totals.sha256,
        collect(&live, None).unwrap().totals.sha256
    );
    let replica = current(&data, "acct_1")
        .unwrap()
        .unwrap()
        .join("persist_manager");
    assert_eq!(
        rows(&collect(&replica, None).unwrap()),
        rows(&collect(&live, None).unwrap())
    );
    // Syncing again without new fills sends none and stores nothing twice.
    let known_now = held(&data, "acct_1").unwrap().unwrap();
    assert!(rows(&collect(&live, Some(&known_now)).unwrap()).is_empty());
    let bytes = exported_after(&live, T0 + 350 * MINUTE, Some(&known_now));
    let again = import(&data, bytes.as_slice()).unwrap();
    assert_eq!(again.totals, account.totals);
    // The same delta no longer fits the extended account.
    let bytes = exported_after(&live, T0 + 400 * MINUTE, Some(&known));
    assert!(import(&data, bytes.as_slice()).is_err());
    // An altered prefix is sent whole.
    let changed = dir.path().join("changed");
    write_store(
        &changed,
        &[
            (10, "BTCUSDC", 1, 101.0, 2.0, "a", false),
            FILLS[2],
            FILLS[4],
        ],
    );
    let full = collect(&changed, Some(&known)).unwrap();
    assert_eq!((rows(&full).len(), full.base), (3, None));
}

fn csv(rows: &[(i64, &str, bool, f64, f64)]) -> String {
    let mut text = String::from(
        "\u{feff}\"Uid\",\"Time(UTC)\",\"Symbol\",\"Side\",\"Position Side\",\"Price\",\"Quantity\",\"Amount\",\"Fee\",\"Realized Profit\",\"Buyer\",\"Maker\",\"Trade Id\",\"Order Id\"\n",
    );
    for (id, (minute, symbol, buy, price, quantity)) in rows.iter().enumerate() {
        let time = chrono::DateTime::from_timestamp_micros(T0 + minute * MINUTE).unwrap();
        text += &format!(
            "\"7\",\"{}\",\"{symbol}\",\"{}\",\"BOTH\",\"{price}\",\"{quantity}\",\"{}\",\"0.01 USDC\",\"0E-8\",\"{buy}\",\"true\",\"{id}\",\"1\"\n",
            time.format("%Y-%m-%d %H:%M:%S"),
            if *buy { "BUY" } else { "SELL" },
            price * quantity,
        );
    }
    text
}

#[test]
fn a_closed_contract_needs_no_later_prices() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    write_store(&live, &FILLS);
    let data = dir.path().join("data");
    let (account, cache) = synced(&data, &live, |_| ());
    write_marks(&data.join("marks"));
    // Prices end with the last trade; 0.1 + 0.2 - 0.3 leaves a residue.
    let day = (T0 - 200 * MINUTE).div_euclid(1440 * MINUTE);
    let folder = data.join("marks/BTCUSDC");
    let path = folder.join(format!("{day}.f64"));
    let last = (T0 - 200 * MINUTE).rem_euclid(1440 * MINUTE) / MINUTE;
    let mut bytes = fs::read(&path).unwrap();
    bytes[(last as usize + 1) * 8..].fill(0xff);
    fs::write(&path, bytes).unwrap();
    let trades = csv(&[
        (-300, "BTCUSDC", true, 100.0, 0.1),
        (-290, "BTCUSDC", true, 100.0, 0.2),
        (-200, "BTCUSDC", false, 103.0, 0.3),
        (-100, "ETHUSDC", true, 9.5, 4.0),
    ]);
    let start = T0 - 400 * MINUTE;
    history::import(&data, "acct_1", start, vec![trades.as_bytes()], |_, _| {
        Ok(None)
    })
    .unwrap();
    let (old, old_cache) = load(&history::dir(&data, "acct_1").unwrap()).unwrap();
    let marks = Marks::new(data.join("marks"));
    let line = |end| {
        let old = Some((&old, &old_cache));
        joined((&account, &cache), old, &marks, None, end)
    };
    let value = serde_json::to_value(line(T0).unwrap()).unwrap();
    let rows = value["symbols"].as_array().unwrap();
    let btc = rows.iter().find(|r| r["name"] == "BTCUSDC").unwrap();
    let pnl = btc["summary"]["nav_change_before_fee_quote"]
        .as_f64()
        .unwrap();
    assert!((pnl - 0.9).abs() < 1e-9);
    // A suspended market keeps its last close, but not for longer than two days.
    let view = |marks: &Marks| {
        let old = Some((&old, &old_cache));
        joined((&account, &cache), old, marks, None, T0)
    };
    let mut bytes = fs::read(&path).unwrap();
    bytes[(last as usize - 50) * 8..].fill(0xff);
    fs::write(&path, bytes).unwrap();
    assert!(view(&Marks::new(data.join("marks"))).is_ok());
    fs::remove_dir_all(&folder).unwrap();
    assert!(view(&Marks::new(data.join("marks"))).is_err());
}

#[test]
fn exported_history_joins_at_the_snapshot_without_changing_the_synced_part() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    write_store(&live, &FILLS);
    let data = dir.path().join("data");
    import(&data, exported(&live, T0 + 100 * MINUTE).as_slice()).unwrap();
    // The snapshot holds 4 ETH: 1 must have been held before these trades.
    let trades = [
        (-300, "BTCUSDC", true, 100.0, 2.0),
        (-200, "BTCUSDC", false, 103.0, 2.0),
        (-100, "ETHUSDC", true, 9.5, 3.0),
        (10, "ETHUSDC", true, 9.5, 3.0),
    ];
    let start = T0 - 400 * MINUTE;
    let load_csv = |text: String, price: Option<f64>| {
        history::import(&data, "acct_1", start, vec![text.as_bytes()], |_, _| {
            Ok(price)
        })
    };
    assert!(load_csv(csv(&trades), None).is_err());
    let unquoted = load_csv(csv(&trades).replace('"', ""), Some(8.0)).unwrap();
    let review = load_csv(csv(&trades), Some(8.0)).unwrap();
    assert_eq!(format!("{unquoted:?}"), format!("{review:?}"));
    assert_eq!((review.fills, review.ignored_after_snapshot), (3, 1));
    assert_eq!(
        review.opening,
        BTreeMap::from([("ETHUSDC".to_string(), 1.0)])
    );

    write_marks(&dir.path().join("marks"));
    let marks = Marks::new(dir.path().join("marks"));
    let (account, cache) = load(&current(&data, "acct_1").unwrap().unwrap()).unwrap();
    let (old, old_cache) = load(&history::dir(&data, "acct_1").unwrap()).unwrap();
    let end = T0 + 99 * MINUTE;
    let view = |from: Option<i64>, to: i64| {
        let line = joined(
            (&account, &cache),
            Some((&old, &old_cache)),
            &marks,
            from,
            to,
        )
        .unwrap();
        serde_json::to_value(line).unwrap()
    };
    // BTC is flat after its last old trade, so later rates are not needed.
    let closed = T0 - 200 * MINUTE;
    assert_eq!(old.closed, BTreeMap::from([("BTCUSDC".into(), closed)]));
    let missing = |through| {
        write_rates(
            &dir.path().join("funding"),
            "BTCUSDC",
            through,
            &[(start, 0.0, Some(100.0))],
        );
        view(None, T0)["funding_missing"].clone()
    };
    assert_eq!(
        missing(closed - MINUTE),
        serde_json::json!(["BTCUSDC", "ETHUSDC"])
    );
    fs::remove_dir_all(dir.path().join("funding")).unwrap();
    assert_eq!(missing(closed), serde_json::json!(["ETHUSDC"]));
    fs::remove_dir_all(dir.path().join("funding")).unwrap();
    let nav = |v: &serde_json::Value| v["summary"]["nav_change_after_fee_quote"].as_f64().unwrap();
    let (all, before, after) = (view(None, end), view(None, T0), view(Some(T0 + 1), end));
    assert!((nav(&all) - nav(&before) - nav(&after)).abs() < 1e-9);
    // History alone: 6 on BTC, ETH valued by minute closes, and the 0.01 charged
    // for each of the three trades instead of any configured rate.
    let close = |ts: i64| 10.0 + (ts / MINUTE - 1).rem_euclid(1440) as f64 / 1000.0;
    let expected = 6.0 + 4.0 * close(T0) - close(start) - 28.5 - 0.03;
    assert!(
        (nav(&before) - expected).abs() < 1e-9,
        "{} {expected}",
        nav(&before)
    );
    for rows in [
        &all["points"],
        &all["symbols"][0]["points"],
        &all["strategies"][0]["points"],
    ] {
        let ts: Vec<_> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p[0].as_f64().unwrap())
            .collect();
        assert!(ts.is_sorted());
    }
    let rows = before["strategies"].as_array().unwrap();
    assert_eq!(
        (rows.len(), &rows[0]["name"]),
        (1, &"__unattributed__".into())
    );
    assert_eq!(rows[0]["summary"], before["summary"]);
    let last = all["points"].as_array().unwrap().last().unwrap()[2]
        .as_f64()
        .unwrap();
    assert!((last - nav(&all)).abs() < 1e-9);
    for group in ["strategies", "symbols"] {
        let sum: f64 = all[group].as_array().unwrap().iter().map(nav).sum();
        assert!((sum - nav(&all)).abs() < 1e-9, "{group}");
    }
    // Charged fees follow the window: a trade at its start is inside it.
    let fee = |v: &serde_json::Value| {
        v["summary"]["estimated_trading_fee_quote"]
            .as_f64()
            .unwrap()
    };
    for (from, trades) in [(-200, 2.0), (-199, 1.0), (-99, 0.0)] {
        let part = view(Some(T0 + from * MINUTE), T0);
        assert!((fee(&part) - 0.01 * trades).abs() < 1e-12, "{from}");
        let rows = part["symbols"].as_array().unwrap();
        assert!((rows.iter().map(fee).sum::<f64>() - fee(&part)).abs() < 1e-12);
        let points = part["points"].as_array().unwrap();
        assert_eq!(points[0][5], 0.0);
        assert!((points.last().unwrap()[5].as_f64().unwrap() - fee(&part)).abs() < 1e-12);
    }
    // A window after the snapshot is untouched by the history.
    let alone = joined(
        (&account, &cache),
        None,
        &marks,
        Some(T0 + 15 * MINUTE),
        end,
    )
    .unwrap();
    assert_eq!(
        view(Some(T0 + 15 * MINUTE), end),
        serde_json::to_value(alone).unwrap()
    );
}

/// The account as published by an export with these openings.
fn synced(
    data: &Path,
    live: &Path,
    change: impl Fn(&mut Meta),
) -> (Account, nav::NavTimelineCache) {
    let mut meta = meta(T0 + 100 * MINUTE);
    change(&mut meta);
    meta.seal().unwrap();
    let mut bytes = Vec::new();
    write_export(&meta, &collect(live, None).unwrap(), &mut bytes).unwrap();
    import(data, bytes.as_slice()).unwrap();
    load(&current(data, "acct_1").unwrap().unwrap()).unwrap()
}

#[test]
fn restated_snapshots_keep_their_fingerprint() {
    // Many quantities, as only some decimals are read back one bit off.
    let positions = (1..2000)
        .map(|n| crate::snapshot::StrategySnapshotPosition {
            strategy_name: format!("s{n}"),
            symbol: "BTCUSDC".into(),
            venue_code: 1,
            quantity: 1e4 / (n as f64).sqrt(),
            reference_price: 100.0 / 3.0,
        })
        .collect();
    let snapshot = StrategyPositionSnapshot {
        source_id: "acct_1".into(),
        snapshot_ts_us: T0,
        positions,
        opening_restatement: None,
    };
    let mut meta = meta(T0);
    meta.strategy_opening = Some(snapshot.clone());
    meta.seal().unwrap();
    let mut read: Meta = serde_json::from_str(&serde_json::to_string(&meta).unwrap()).unwrap();
    assert_ne!(read.strategy_opening, Some(snapshot.clone()));
    read.restore().unwrap();
    let restored = read.strategy_opening.unwrap();
    assert_eq!(restored, snapshot);
    assert_eq!(
        restored.fingerprint().unwrap(),
        snapshot.fingerprint().unwrap()
    );
}

#[test]
fn history_ends_where_each_kind_of_opening_starts() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    write_store(&live, &FILLS);
    let end = T0 + 99 * MINUTE;
    let start = T0 - 400 * MINUTE;
    let run = |name: &str, change: &dyn Fn(&mut Meta), files: &[&str]| {
        let data = dir.path().join(name);
        let (account, cache) = synced(&data, &live, change);
        write_marks(&data.join("marks"));
        let marks = Marks::new(data.join("marks"));
        let inputs = files.iter().map(|text| text.as_bytes()).collect();
        let review = history::import(&data, "acct_1", start, inputs, |_, _| Ok(Some(8.0))).unwrap();
        let (old, old_cache) = load(&history::dir(&data, "acct_1").unwrap()).unwrap();
        let old = Some((&old, &old_cache));
        let line = joined((&account, &cache), old, &marks, None, end).unwrap();
        (account, review, serde_json::to_value(line).unwrap())
    };
    let names = |line: &serde_json::Value| {
        let rows = line["strategies"].as_array().unwrap().iter();
        rows.map(|r| r["name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };

    // A later strategy opening replaces the account snapshot: "a" holds 3 BTC
    // against 1 of "b", so the account holds 2 after the fill at minute 10.
    let older = csv(&[(-300, "BTCUSDC", true, 100.0, 2.0)]);
    let newer = csv(&[(10, "ETHUSDC", true, 100.0, 1.0)]);
    let newer = newer.replace("\"0\",\"1\"", "\"7\",\"1\"");
    let position = |strategy: &str, quantity| crate::snapshot::StrategySnapshotPosition {
        strategy_name: strategy.into(),
        symbol: "BTCUSDC".into(),
        venue_code: 1,
        quantity,
        reference_price: 100.0,
    };
    let strategies = |meta: &mut Meta| {
        meta.strategy_opening = Some(StrategyPositionSnapshot {
            source_id: "acct_1".into(),
            snapshot_ts_us: T0 + 15 * MINUTE,
            positions: vec![position("a", 3.0), position("b", -1.0)],
            opening_restatement: None,
        });
    };
    let (account, review, line) = run("strategies", &strategies, &[&older, &newer]);
    assert_eq!(account.cut().unwrap().unwrap().0, T0 + 15 * MINUTE);
    assert_eq!((review.fills, review.cut_us), (2, T0 + 15 * MINUTE));
    // 2 BTC were bought in the file; the ETH bought must have closed a short.
    assert_eq!(
        review.opening,
        BTreeMap::from([("ETHUSDC".to_string(), -1.0)])
    );
    assert!(names(&line).iter().any(|name| name == "a"));
    // Online values it from the strategy opening alone; the join only adds.
    let last = line["points"].as_array().unwrap().last().unwrap()[2].as_f64();
    let total = line["summary"]["nav_change_after_fee_quote"].as_f64();
    assert!((last.unwrap() - total.unwrap()).abs() < 1e-9);

    // Trades in the cut's own second: the one synced after it is not repeated.
    let on = |meta: &mut Meta| meta.snapshot_ts_us = Some(T0 + 20 * MINUTE);
    let just_before = |meta: &mut Meta| meta.snapshot_ts_us = Some(T0 + 20 * MINUTE - 1);
    let old = (-300, "BTCUSDC", true, 100.0, 2.0);
    let trades = csv(&[old, (20, "BTCUSDC", false, 104.0, 3.0)]);
    let (_, review, _) = run("on", &on, &[&trades]);
    assert_eq!((review.fills, review.kept_in_shared_second), (2, 1));
    let time = |us| {
        let time = chrono::DateTime::from_timestamp_micros(us).unwrap();
        time.format("%H:%M:%S").to_string()
    };
    let at = T0 + 20 * MINUTE;
    let trades = trades.replace(&time(at), &time(at - 1_000_000));
    let (_, review, _) = run("just_before", &just_before, &[&trades]);
    assert_eq!((review.fills, review.ignored_after_snapshot), (1, 1));

    // Without any snapshot the synced part starts flat, a second before its
    // first fill; that fill in the export is not counted twice.
    let bare = |meta: &mut Meta| {
        meta.snapshot_ts_us = None;
        meta.opening.clear();
    };
    let trades = csv(&[
        (-300, "BTCUSDC", true, 100.0, 2.0),
        (-200, "BTCUSDC", false, 101.0, 2.0),
        (10, "BTCUSDC", true, 100.0, 2.0),
    ]);
    let (account, review, line) = run("bare", &bare, &[&trades]);
    let cut = account.cut().unwrap().unwrap();
    let second = 1_000_000;
    assert_eq!(cut.0, ((T0 + 10 * MINUTE) / second - 1) * second);
    assert!(cut.1.is_empty() && review.opening.is_empty());
    assert_eq!((review.fills, review.ignored_after_snapshot), (2, 1));
    assert_eq!(line["summary"]["fill_count"], 2 + 4);
}

#[test]
fn sync_is_due_by_each_accounts_own_interval_and_failures_retry_sooner() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    fs::create_dir_all(data.join("accounts/acct_1")).unwrap();
    let hour = 3_600_000;
    let now = 1_000 * hour;
    let due = |at| settings::due(data, at).unwrap() == ["acct_1"];
    let hours = |value| {
        let own = settings::AccountSettings {
            start_ms: None,
            sync_hours: value,
        };
        settings::update(data, |s| s.set_account("acct_1", own, (None, None)))
    };
    assert!(due(now));
    settings::record_start(data, "acct_1", now).unwrap();
    assert!(!due(now + hour / 4) && due(now + hour / 2));
    settings::record_finish(data, "acct_1", now + 1, true).unwrap();
    assert!(!due(now + 6 * hour - 1) && due(now + 6 * hour));
    hours(Some(2)).unwrap();
    assert!(!due(now + 2 * hour - 1) && due(now + 2 * hour));
    hours(Some(0)).unwrap();
    assert!(!due(now + 9_999 * hour));
    assert!(hours(Some(169)).is_err());
}

struct Browser {
    client: reqwest::Client,
    base: String,
    cookie: String,
}

impl Browser {
    async fn call(&mut self, method: &str, path: &str, body: serde_json::Value) -> (u16, String) {
        let url = format!("{}{path}", self.base);
        let request = self.client.request(method.parse().unwrap(), url);
        let response = request
            .header("cookie", &self.cookie)
            .json(&body)
            .send()
            .await
            .unwrap();
        if let Some(cookie) = response.headers().get("set-cookie") {
            let cookie = cookie.to_str().unwrap();
            assert!(cookie.contains("HttpOnly; SameSite=Strict"));
            self.cookie = cookie.split(';').next().unwrap().to_string();
        }
        (response.status().as_u16(), response.text().await.unwrap())
    }
}

#[tokio::test]
async fn login_guards_every_api_and_the_configured_hour_is_the_zero_point() {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    write_store(&live, &FILLS);
    let data = dir.path().join("data");
    import(&data, exported(&live, T0 + 100 * MINUTE).as_slice()).unwrap();
    write_marks(&data.join("marks"));
    fs::create_dir_all(data.join("marks/coverage")).unwrap();
    let end = T0 + 99 * MINUTE;
    fs::write(data.join("marks/coverage/acct_1"), end.to_string()).unwrap();
    settings::update(&data, |s| s.set_password("alice", "secret")).unwrap();
    let text = fs::read_to_string(data.join("settings.json")).unwrap();
    assert!(!text.contains("secret"));

    let app = serve::test_router(&data, None).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let browser = || Browser {
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        base: base.clone(),
        cookie: String::new(),
    };
    let mut web = browser();
    let line = "/api/timeline?sourceId=acct_1";
    let own = "/api/accounts/acct_1/settings";
    for (method, path) in [
        ("GET", "/api/accounts"),
        ("GET", line),
        ("GET", "/api/session"),
        ("GET", "/api/users"),
        ("POST", "/api/users"),
        ("PUT", "/api/users"),
        ("DELETE", "/api/users/alice"),
        ("PUT", own),
    ] {
        assert_eq!(
            web.call(method, path, json!({})).await.0,
            401,
            "{method} {path}"
        );
    }
    let user = |name: &str, password: &str| json!({"username": name, "password": password});
    assert_eq!(
        web.call("POST", "/api/login", user("alice", "wrong1"))
            .await
            .0,
        401
    );
    assert_eq!(
        web.call("POST", "/api/login", user("alice", "secret"))
            .await
            .0,
        200
    );

    let hour = 3_600_000;
    let start = (T0 / 1000).div_euclid(hour) * hour + hour;
    assert!(start * 1000 < end);
    let set = |start: Option<i64>| json!({"start_ms": start, "sync_hours": 3});
    for bad in [start + 1, start - 2 * hour, start + 24 * hour] {
        assert_eq!(web.call("PUT", own, set(Some(bad))).await.0, 400);
    }
    assert_eq!(web.call("PUT", own, set(Some(start))).await.0, 204);
    let parse = |body: (u16, String)| serde_json::from_str::<Value>(&body.1).unwrap();
    let row = parse(web.call("GET", "/api/accounts", json!({})).await);
    assert_eq!(
        (&row[0]["start_ms"], &row[0]["sync_hours"]),
        (&json!(start), &json!(3))
    );
    assert_eq!(row[0]["data_start_ms"], json!(T0 / 1000));
    // Asking for everything, or for earlier, both begin at zero at that hour.
    let all = parse(web.call("GET", line, json!({})).await);
    assert_eq!(
        (&all["start_ms"], &all["points"][0][2]),
        (&json!(start), &json!(0.0))
    );
    let early = format!("{line}&startMs={}", T0 / 1000);
    assert_eq!(all, parse(web.call("GET", &early, json!({})).await));

    // A new user; changing that password signs only that user out.
    assert_eq!(
        web.call("POST", "/api/users", user("bob", "short")).await.0,
        400
    );
    assert_eq!(
        web.call("POST", "/api/users", user("bob", "secret2"))
            .await
            .0,
        204
    );
    let mut bob = browser();
    bob.call("POST", "/api/login", user("bob", "secret2")).await;
    assert_eq!(bob.call("GET", "/api/session", json!({})).await.0, 200);
    assert_eq!(
        web.call("PUT", "/api/users", user("bob", "secret3"))
            .await
            .0,
        204
    );
    assert_eq!(bob.call("GET", "/api/session", json!({})).await.0, 401);
    assert_eq!(
        web.call("PUT", "/api/users", user("alice", "secret4"))
            .await
            .0,
        204
    );
    assert_eq!(web.call("GET", "/api/session", json!({})).await.0, 200);
    assert_eq!(
        web.call("DELETE", "/api/users/alice", json!({})).await.0,
        400
    );
    assert_eq!(web.call("DELETE", "/api/users/bob", json!({})).await.0, 204);
    assert_eq!(web.call("POST", "/api/logout", json!({})).await.0, 204);
    assert_eq!(web.call("GET", "/api/session", json!({})).await.0, 401);
}

/// Needs a database made by `deploy/offline_nav/pg.sh init`:
/// `OFFLINE_LABELS_SOCKET=.../pg/run cargo test --lib labels_ -- --ignored`
#[tokio::test]
#[ignore = "needs a disposable PostgreSQL"]
async fn labels_are_kept_per_account_and_checked() {
    use serde_json::{Value, json};
    let socket = std::env::var("OFFLINE_LABELS_SOCKET").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    write_store(&live, &FILLS);
    let data = dir.path().join("data");
    import(&data, exported(&live, T0 + 100 * MINUTE).as_slice()).unwrap();
    settings::update(&data, |s| s.set_password("alice", "secret")).unwrap();
    let app = serve::test_router(&data, Some(labels::connect(Path::new(&socket)))).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut web = Browser {
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        base: format!("http://{}", listener.local_addr().unwrap()),
        cookie: String::new(),
    };
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let all = "/api/labels?sourceId=acct_1";
    assert_eq!(web.call("GET", all, json!({})).await.0, 401);
    let user = json!({"username": "alice", "password": "secret"});
    assert_eq!(web.call("POST", "/api/login", user).await.0, 200);
    let draft = |source: &str, ts: i64, kind: &str, text: &str| json!({"source_id": source, "ts_ms": ts, "kind": kind, "text": text});
    let ts = T0 / 1000;
    for (bad, status) in [
        (draft("nobody", ts, "fee", "x"), 404),
        (draft("acct_1", ts, "fee", "  "), 400),
        (draft("acct_1", ts, "else", "x"), 400),
        (draft("acct_1", T0, "fee", "x"), 400),
        (draft("acct_1", ts, "fee", &"长".repeat(201)), 400),
    ] {
        assert_eq!(web.call("POST", "/api/labels", bad).await.0, status);
    }
    let add = draft("acct_1", ts, "strategy", " 切换到 '策略' B ");
    let added: Value = serde_json::from_str(&web.call("POST", "/api/labels", add).await.1).unwrap();
    let id = added["id"].as_i64().unwrap();
    let path = format!("/api/labels/{id}");
    let change = draft("acct_1", ts + 1, "fee", "费率 1.2 → 1.0");
    assert_eq!(web.call("PUT", &path, change.clone()).await.0, 204);
    let rows: Value = serde_json::from_str(&web.call("GET", all, json!({})).await.1).unwrap();
    let row = rows.as_array().unwrap().iter().find(|r| r["id"] == id);
    let mut expected = change.clone();
    expected["id"] = json!(id);
    expected["created_by"] = json!("alice");
    assert_eq!(row, Some(&expected));
    assert_eq!(web.call("DELETE", &path, json!({})).await.0, 204);
    assert_eq!(web.call("DELETE", &path, json!({})).await.0, 404);
    assert_eq!(web.call("PUT", &path, change).await.0, 404);
}

#[test]
fn a_fee_schedule_charges_each_fill_at_the_rate_of_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    write_store(&live, &FILLS);
    let data = dir.path().join("data");
    let (mut account, cache) = synced(&data, &live, |_| ());
    write_marks(&data.join("marks"));
    let marks = Marks::new(data.join("marks"));
    let end = T0 + 99 * MINUTE;
    let view = |account: &Account, from: i64| {
        let line = timeline(
            &cache,
            &marks,
            account,
            Some(T0 + from * MINUTE),
            end,
            false,
        );
        serde_json::to_value(line.unwrap()).unwrap()
    };
    let before = view(&account, 1);
    assert!(
        fees::scheduled(&data, &account.meta, &cache)
            .unwrap()
            .is_none()
    );
    fs::create_dir_all(data.join("fee_rates")).unwrap();
    let path = data.join("fee_rates/acct_1.json");
    let write = |text: String| fs::write(&path, text).unwrap();
    write(format!(
        r#"[{{"from_ms":{},"maker":-0.00003,"taker":0.0003,"maker_by_symbol":{{"ETHUSDC":0.0}}}},{{"from_ms":{},"maker":0.0001,"taker":0.0005}}]"#,
        (T0 - MINUTE) / 1000,
        (T0 + 30 * MINUTE) / 1000,
    ));
    account.fees = fees::scheduled(&data, &account.meta, &cache)
        .unwrap()
        .map(std::sync::Arc::new);
    let all = view(&account, 1);
    let num = |v: &serde_json::Value, key: &str| v["summary"][key].as_f64().unwrap();
    let fee = |v: &serde_json::Value| num(v, "estimated_trading_fee_quote");
    // Minutes 10 maker, 20 taker, 30 ETH taker at the new rate, 90 taker.
    let expected = 200.0 * -0.00003 + 312.0 * 0.0003 + (44.0 + 99.0) * 0.0005;
    assert!(
        (fee(&all) - expected).abs() < 1e-12,
        "{} {expected}",
        fee(&all)
    );
    for group in ["symbols", "strategies"] {
        let rows = all[group].as_array().unwrap();
        assert!(
            (rows.iter().map(fee).sum::<f64>() - expected).abs() < 1e-12,
            "{group}"
        );
        for row in rows.iter().chain([&all]) {
            let last = row["points"].as_array().unwrap().last().unwrap();
            assert!((last[5].as_f64().unwrap() - fee(row)).abs() < 1e-12);
            assert_eq!(row["points"][0][5], 0.0);
            let after = num(row, "nav_change_before_fee_quote") - fee(row);
            assert!((num(row, "nav_change_after_fee_quote") - after).abs() < 1e-12);
        }
    }
    for key in [
        "nav_change_before_fee_quote",
        "volume_quote",
        "floating_pnl_quote",
    ] {
        assert_eq!(num(&all, key), num(&before, key));
    }
    // Only the last fill is inside this window.
    assert!((fee(&view(&account, 60)) - 99.0 * 0.0005).abs() < 1e-12);
    for bad in [r#"[]"#, r#"[{"from_ms":1,"maker":1.2,"taker":3.2}]"#] {
        write(bad.into());
        assert!(fees::scheduled(&data, &account.meta, &cache).is_err());
    }
}

#[test]
fn missing_roles_come_from_the_exported_trades() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    write_store(&live, &FILLS);
    {
        // The taker fills at 20 and 90 are stored with an unknown role.
        let options = Options::default();
        let db = DB::open_cf(&options, &live, ["default", UNIFORM_ORDERS_CF]).unwrap();
        let cf = db.cf_handle(UNIFORM_ORDERS_CF).unwrap();
        for index in [2, 5] {
            let key = format!("{:020}", T0 + FILLS[index].0 * MINUTE);
            let mut row = payload(FILLS[index]);
            *row.last_mut().unwrap() = 0;
            db.put_cf(cf, key, row).unwrap();
        }
    }
    let data = dir.path().join("data");
    synced(&data, &live, |_| ());
    let generation = current(&data, "acct_1").unwrap().unwrap();
    let path = roles::path(&data, "acct_1").unwrap();
    let volumes = || {
        let (_, cache) = load_with_roles(&generation, Some(&path)).unwrap();
        let totals = cache.dashboard_report().aggregate.totals.clone();
        (
            totals.maker_volume_quote,
            totals.taker_volume_quote,
            totals.unknown_liquidity_volume_quote,
        )
    };
    let (maker, taker, unknown) = volumes();
    // At 91 the price differs, so the fill at 90 has no trade of its own.
    let text = csv(&[
        (10, "BTCUSDC", true, 100.0, 2.0),
        (20, "BTCUSDC", false, 104.0, 3.0),
        (30, "ETHUSDC", false, 11.0, 4.0),
        (90, "BTCUSDC", false, 98.0, 1.0),
    ]);
    let review = roles::import(&data, "acct_1", vec![text.as_bytes()]).unwrap();
    assert_eq!((review.unmarked, review.found), (2, 1));
    assert_eq!((review.marked, review.marked_found), (2, 2));
    // The export calls every trade a maker; the stored roles are not replaced.
    assert_eq!((review.marked_agree, review.trades_left), (1, 1));
    let after = volumes();
    assert_eq!(after.0 - maker, 312.0);
    assert_eq!(after.0 + after.1 + after.2, maker + taker + unknown);
    assert!(after.1 >= 44.0);
}
