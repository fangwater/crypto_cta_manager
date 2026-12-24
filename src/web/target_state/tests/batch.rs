//! Exercise the real JSON route and machine/session middleware on an isolated
//! loopback socket. No SQL, exchange or production IPC is used.
use super::*;
use serde_json::{Value, json};

struct Http {
    task: tokio::task::JoinHandle<()>,
    url: String,
    client: reqwest::Client,
}

impl Drop for Http {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Http {
    async fn start(state: &WebState) -> Self {
        state.pool.close().await;
        let app = position_publish_routes().with_state(state.clone()).layer(
            middleware::from_fn_with_state(
                AuthMiddlewareState {
                    pool: state.pool.clone(),
                    targets: state.targets.clone(),
                    configured_source_ids: state
                        .config
                        .sources
                        .iter()
                        .map(|s| s.id.clone())
                        .collect(),
                    config: state.config.clone(),
                },
                auth_middleware,
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}{}",
            listener.local_addr().unwrap(),
            POSITION_BATCH_PUBLISH_PATH
        );
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        Self {
            task,
            url,
            client: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(4))
                .build()
                .unwrap(),
        }
    }
    fn post(&self, value: &Value) -> reqwest::RequestBuilder {
        self.client.post(&self.url).json(value)
    }
}

fn items() -> Value {
    json!({"strategies":[
        {"strategy_name":"beta","targets":{"BTCUSDT":{"qty":-2,"signal":-1}}},
        {"strategy_name":"alpha","targets":{"btcusdt":3,"ETHUSDT":"clear"}}
    ]})
}

fn catalog() -> Catalog {
    let mut catalog = Catalog::default();
    for name in ["alpha", "beta"] {
        catalog.entries.insert(name.into(), entry(name, 0., 1));
    }
    catalog
}

#[tokio::test]
async fn batch_http_authorizes_each_name_and_archives_separate_versions_in_input_order() {
    let (_dir, state, _, _, _) = crate::web::tests::timeline_test_state(90);
    let mut catalog = catalog();
    for (name, token) in [("alpha", "key-a"), ("beta", "key-b")] {
        catalog
            .entries
            .get_mut(name)
            .unwrap()
            .access
            .publish_token_hash = Some(auth::publish_token_hash(token));
    }
    catalog
        .fallback_hashes
        .push(auth::publish_token_hash("shared"));
    state
        .targets
        .install(catalog.clone(), &state.position_archive)
        .unwrap();
    let http = Http::start(&state).await;
    let mixed_headers = http
        .post(&items())
        .header(PUBLISH_TOKEN_HEADER, "shared")
        .header(BATCH_TOKENS_HEADER, r#"{"alpha":"key-a"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(mixed_headers.status(), StatusCode::BAD_REQUEST);
    for token in ["key-a", "key-b", "wrong"] {
        let response = http
            .post(&items())
            .header(PUBLISH_TOKEN_HEADER, token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    for (tokens, expected) in [
        (r#"{"beta":"key-b","alpha":"wrong"}"#, StatusCode::FORBIDDEN),
        (r#"{"beta":"key-a","alpha":"key-b"}"#, StatusCode::FORBIDDEN),
        (
            r#"{"alpha":"key-a","alpha":"key-b"}"#,
            StatusCode::BAD_REQUEST,
        ),
        (r#"{"unknown":"key-a"}"#, StatusCode::BAD_REQUEST),
        ("not-json", StatusCode::BAD_REQUEST),
    ] {
        let response = http
            .post(&items())
            .header(BATCH_TOKENS_HEADER, tokens)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        assert!(!response.text().await.unwrap().contains("key-"));
    }
    let mut missing = items();
    missing["strategies"][1]["strategy_name"] = json!("new");
    assert_eq!(
        http.post(&missing)
            .header(PUBLISH_TOKEN_HEADER, "shared")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    state.targets.insert_session(
        "owner",
        AuthUser {
            user_id: 1,
            username: "owner".into(),
            role: "user".into(),
        },
        unix_now_us() + 60_000_000,
    );
    assert_eq!(
        http.post(&missing)
            .header(header::COOKIE, "cta_session=owner")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(state.targets.current("new").is_none());
    assert_eq!(state.targets.persistence_status(), (0, 0, false));
    assert_eq!(state.targets.current("beta").unwrap().updated_at_us, 1);

    let result = http
        .post(&items())
        .header(BATCH_TOKENS_HEADER, r#"{"alpha":"key-a","beta":"key-b"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), StatusCode::OK);
    assert_eq!(result.headers()[header::CACHE_CONTROL], "no-store");
    let body = result.json::<Value>().await.unwrap();
    assert!(!body.to_string().contains("key-"));
    let rows = &body["strategies"];
    assert_eq!(rows[0]["strategy_name"], "beta");
    assert_eq!(rows[1]["strategy_name"], "alpha");
    assert_eq!(rows[1]["targets"]["BTCUSDT"]["qty"], 3.0);
    assert_eq!(rows[0]["updated_at_us"], rows[1]["updated_at_us"]);
    assert_eq!(rows[1]["publishes"], json!([]));
    assert_eq!(state.targets.persistence_status(), (2, 2, false));
    let before = state.targets.current("beta").unwrap().updated_at_us;
    for (header, credential) in [
        (PUBLISH_TOKEN_HEADER, "shared"),
        ("cookie", "cta_session=owner"),
    ] {
        assert_eq!(
            http.post(&items())
                .header(header, credential)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    // A session seen by middleware may be revoked while queued behind an
    // overlapping update. Do not trust that stale extension after admission.
    let user = state.targets.session("owner").unwrap();
    state.targets.remove_session("owner");
    let mut headers = HeaderMap::new();
    headers.insert(header::COOKIE, "cta_session=owner".parse().unwrap());
    let result = save_position_batch(
        State(state.clone()),
        ConnectInfo("127.0.0.1:1".parse().unwrap()),
        Some(Extension(user)),
        headers,
        Json(serde_json::from_value(items()).unwrap()),
    )
    .await
    .unwrap_or_else(|error| panic!("{}", error.0));
    assert_eq!(result.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(state.targets.persistence_status(), (6, 2, false));
    assert!(state.targets.current("beta").unwrap().updated_at_us > before);
    state
        .targets
        .flush_archive(&state.position_archive)
        .await
        .unwrap();
    // The two later identical batches repeat within the heartbeat interval:
    // they are published and recoverable, but archived only once.
    let messages = state.position_archive.scan_from(0).unwrap();
    assert_eq!(messages.len(), 2);
    for pair in messages.chunks_exact(2) {
        assert_eq!(pair[0].received_at_us, pair[1].received_at_us);
        assert_eq!(pair[0].seq + 1, pair[1].seq);
        assert_eq!(pair[0].strategy.strategy_name, "beta");
        assert_eq!(pair[0].strategy.targets["BTCUSDT"].signal, -1);
        assert!(pair[1].strategy.targets["ETHUSDT"].clear);
    }
    let recovered = Targets::default();
    recovered.install(catalog, &state.position_archive).unwrap();
    for name in ["alpha", "beta"] {
        assert_eq!(state.targets.current(name), recovered.current(name));
    }
}

#[tokio::test]
async fn batch_rejects_malformed_or_over_capacity_without_accepting_a_prefix() {
    let (_dir, state, _, _, _) = crate::web::tests::timeline_test_state(90);
    state
        .targets
        .install(catalog(), &state.position_archive)
        .unwrap();
    let http = Http::start(&state).await;
    let a = items()["strategies"][0].clone();
    for strategies in [
        json!([]),
        json!([a, a]),
        json!(vec![a.clone(); 65]),
        json!([a,{"strategy_name":"alpha"}]),
        json!([a,{"strategy_name":"alpha","targets":{},"typo":1}]),
        json!([a,{"strategy_name":"alpha","targets":{},"paced_twap_minutes":0}]),
        json!([a,{"strategy_name":"alpha","targets":{},"paced_twap_minutes":61}]),
        json!([a,{"strategy_name":"alpha","targets":{},"paced_twap_minutes":2.5}]),
        json!([a,{"strategy_name":"alpha","targets":{"BTCUSDT":{"qty":1,"signal":3}}}]),
        json!([a,{"strategy_name":"alpha","targets":{"BTCUSDT":1,"btcusdt":2}}]),
        json!([a,{"strategy_name":"alpha","targets":{"BTCUSDT":1},"symbol_order_strategy_overrides":{"BTCUSDT":"missing"}}]),
    ] {
        assert!(
            http.post(&json!({"strategies": strategies}))
                .send()
                .await
                .unwrap()
                .status()
                .is_client_error()
        );
    }
    let duplicate =
        r#"{"strategies":[{"strategy_name":"alpha","targets":{"BTCUSDT":1,"BTCUSDT":2}}]}"#;
    assert!(
        http.client
            .post(&http.url)
            .header(header::CONTENT_TYPE, "application/json")
            .body(duplicate)
            .send()
            .await
            .unwrap()
            .status()
            .is_client_error()
    );
    assert_eq!(state.targets.persistence_status(), (0, 0, false));
    for n in 0..MAX_PENDING_ARCHIVES - 1 {
        state.targets.accept(entry("other", 0., n as i64 + 1));
    }
    assert_eq!(
        http.post(&items()).send().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        state.targets.persistence_status(),
        (MAX_PENDING_ARCHIVES - 1, 1, false)
    );
    assert_eq!(state.targets.current("beta").unwrap().updated_at_us, 1);
    assert_eq!(state.targets.current("alpha").unwrap().updated_at_us, 1);
    // The remaining slot is still available for a legacy single POST.
    let response = http
        .client
        .post(http.url.strip_suffix("/batch").unwrap())
        .json(&a)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap()["strategy_name"],
        "beta"
    );
    assert_eq!(state.targets.persistence_status().0, MAX_PENDING_ARCHIVES);
}

#[tokio::test]
#[ignore = "requires EXEC_REDIS_TEST_SERVER_BIN pointing to an isolated redis-server binary"]
async fn batch_http_commits_all_sources_together_and_notifies_once_per_confirmed_source() {
    use redis::AsyncCommands;
    let (_dir, mut state, id, _, _) = crate::web::tests::timeline_test_state(90);
    let (_server, runtime, mut control, _) = crate::redis_runtime::tests::isolated_redis().await;
    state.redis_runtime = runtime;
    let (hub, receive) = ReloadNotifyHub::capture();
    state.reload_notify = hub;
    let config = Arc::make_mut(&mut state.config);
    let source = &mut config.sources[0];
    source.exec_config_url = Some("http://127.0.0.1:1".into());
    source.exec_viz_url = None;
    source.env_path = None;
    let mut other = source.clone();
    other.id = "other".into();
    other.venue = "okex-futures".into();
    config.sources.push(other);
    let mut catalog = catalog();
    catalog.entries.insert("stop".into(), entry("stop", 0., 1));
    catalog.orders.push(strategy_catalog::OrderStrategy {
        strategy_name: "paced".into(),
        order_parameters: OrderParameters {
            algorithm: ExecutionAlgorithm::PacedTwap,
            signal_execution_enabled: false,
            ..Default::default()
        },
        updated_at_us: 1,
    });
    for (source, name, shares) in [
        (&*id, "alpha", 2.),
        (&*id, "beta", 3.),
        (&*id, "stop", 0.),
        ("other", "stop", 1.),
    ] {
        catalog.bindings.push(strategy_catalog::AccountBinding {
            source_id: source.into(),
            binding_name: name.into(),
            position_strategy_name: name.into(),
            order_strategy_name: "paced".into(),
            shares,
            updated_at_us: 1,
        });
        catalog.fees.insert(source.into(), 0.0001.into());
    }
    state
        .targets
        .install(catalog.clone(), &state.position_archive)
        .unwrap();
    let mut body = items();
    body["strategies"]
        .as_array_mut()
        .unwrap()
        .push(json!({"strategy_name":"stop","targets":{"BTCUSDT":"clear"}}));
    let http = Http::start(&state).await;
    assert_eq!(
        http.post(&body).send().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(state.targets.persistence_status(), (0, 0, false));
    drop(http);
    state.account_modes = Arc::new(account_mode::AccountModes::verified_fixture(&id));
    let http = Http::start(&state).await;
    let prefix = format!("{id}:binance-futures:batch_exec:");
    let active = format!("{prefix}strategy_names");
    let _: () = control.set(&active, r#"["existing"]"#).await.unwrap();
    // Failure in the very last market of the last binding: no strategy key,
    // index or reload hint may have escaped for either account.
    let removed = "other:okex-margin:batch_exec:removed_strategy_names";
    let _: () = control.set(removed, r#"["stop"]"#).await.unwrap();
    assert_eq!(
        http.post(&body).send().await.unwrap().status(),
        StatusCode::BAD_GATEWAY
    );
    assert!(receive().is_none());
    assert_eq!(
        control.get::<_, String>(&active).await.unwrap(),
        r#"["existing"]"#
    );
    assert_eq!(control.keys::<_, Vec<String>>("*").await.unwrap().len(), 2);
    assert_eq!(state.targets.persistence_status(), (3, 3, false));
    let _: () = control.del(removed).await.unwrap();

    let response = http.post(&body).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let saved = response.json::<Value>().await.unwrap();
    let results = saved["strategies"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    let version = results[0]["publishes"][0]["published"]["updated_at_us"]
        .as_i64()
        .unwrap();
    for row in results {
        assert_eq!(row["publishes"].as_array().unwrap().len(), 1);
        assert_eq!(row["publishes"][0]["published"]["updated_at_us"], version);
    }
    let mut woke = BTreeMap::new();
    while let Some((source, hint)) = receive() {
        assert_eq!(hint.updated_at_us, version);
        assert!(woke.insert(source, hint.strategy_name).is_none());
    }
    assert_eq!(
        woke,
        BTreeMap::from([(id.clone(), String::new()), ("other".into(), "stop".into())])
    );
    assert_eq!(
        control.get::<_, String>(&active).await.unwrap(),
        r#"["alpha","beta","existing"]"#
    );
    for (name, qty) in [("alpha", 6.), ("beta", -6.)] {
        let raw: String = control.get(format!("{prefix}{name}")).await.unwrap();
        let value: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["updated_at_us"], version);
        assert_eq!(value["algorithm"], "paced_twap");
        assert_eq!(value["targets"]["BTCUSDT"]["qty"], qty);
        assert_eq!(value["targets"]["BTCUSDT"]["signal"], 0);
    }
    for market in ["okex-futures", "okex-margin"] {
        let raw: String = control
            .get(format!("other:{market}:batch_exec:stop"))
            .await
            .unwrap();
        let value: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["updated_at_us"], version);
        if market == "okex-margin" {
            assert_eq!(value["targets"], json!({}));
        } else {
            assert_eq!(value["targets"]["BTCUSDT"]["qty"], "clear");
        }
    }
    assert_eq!(state.targets.persistence_status(), (6, 3, false));
    state
        .targets
        .flush_archive(&state.position_archive)
        .await
        .unwrap();
    let messages = state.position_archive.scan_from(0).unwrap();
    assert_eq!(messages.len(), 6);
    assert_eq!(messages[3].published_accounts[0].shares, 3.);
    assert_eq!(messages[3].strategy.targets["BTCUSDT"].signal, -1);
    assert_eq!(messages[4].published_accounts[0].shares, 2.);
    assert_eq!(messages[5].published_accounts.len(), 1);
    assert_eq!(messages[5].published_accounts[0].source_id, "other");
}

#[tokio::test]
#[ignore = "requires EXEC_REDIS_TEST_SERVER_BIN pointing to an isolated redis-server binary"]
async fn batch_shares_one_optional_viz_snapshot_without_leaking_hidden_accounts() {
    use std::sync::atomic::AtomicUsize;
    let (_dir, mut state, id, _, _) = crate::web::tests::timeline_test_state(90);
    let (_server, runtime, _, _) = crate::redis_runtime::tests::isolated_redis().await;
    state.redis_runtime = runtime;
    let (hub, receive) = ReloadNotifyHub::capture();
    state.reload_notify = hub;
    state.targets = Arc::new(Targets::new(BTreeSet::from([id.clone()])));
    state.account_modes = Arc::new(account_mode::AccountModes::verified_fixture(&id));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = &mut Arc::make_mut(&mut state.config).sources[0];
    source.exec_config_url = Some("http://127.0.0.1:1".into());
    source.exec_viz_url = Some(format!("http://{}", listener.local_addr().unwrap()));
    source.env_path = None;
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let app = Router::new().route("/snapshot",get(move ||async move {
        counter.fetch_add(1,Ordering::SeqCst);
        let rows = (0..6).map(|n|json!({"strategy_name":format!("binding{n}"),"symbol":"BTCUSDT","current_qty":n+10})).collect::<Vec<_>>();
        Json(json!({"entries":[{"type":"exec_pre_trade_state","entry":{"ts_ms":12345,"position_ready":true,"rows":rows}}]}))
    }));
    let viz = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut catalog = Catalog::default();
    catalog.orders.push(strategy_catalog::OrderStrategy {
        strategy_name: "default".into(),
        order_parameters: Default::default(),
        updated_at_us: 1,
    });
    catalog.fees.insert(id.clone(), 0.0001.into());
    let mut strategies = Vec::new();
    for i in 0..6 {
        let name = format!("template{i}");
        catalog.entries.insert(name.clone(), entry(&name, 0., 1));
        strategies.push(json!({"strategy_name":name,"targets":{"BTCUSDT":i}}));
        catalog.bindings.push(strategy_catalog::AccountBinding {
            source_id: id.clone(),
            binding_name: format!("binding{i}"),
            position_strategy_name: name,
            order_strategy_name: "default".into(),
            shares: 1.,
            updated_at_us: 1,
        });
    }
    state
        .targets
        .install(catalog, &state.position_archive)
        .unwrap();
    state.targets.insert_session(
        "owner",
        AuthUser {
            user_id: 1,
            username: "owner".into(),
            role: "user".into(),
        },
        unix_now_us() + 60_000_000,
    );
    let http = Http::start(&state).await;
    let response = http
        .post(&json!({"strategies":strategies}))
        .header(header::COOKIE, "cta_session=owner")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<Value>().await.unwrap();
    for row in body["strategies"].as_array().unwrap() {
        assert_eq!(row["publishes"], json!([]));
    }
    assert_eq!(receive().unwrap().0, id);
    assert!(receive().is_none());
    state
        .targets
        .flush_archive(&state.position_archive)
        .await
        .unwrap();
    let _drained = tokio::time::timeout(Duration::from_secs(5), state.factual_jobs.acquire_many(4))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let messages = state.position_archive.scan_from(0).unwrap();
    assert_eq!(messages.len(), 6);
    for (i, msg) in messages.iter().enumerate() {
        assert_eq!(msg.factual_positions[0].source_id, id);
        assert_eq!(msg.factual_positions[0].positions[0].qty, (i + 10) as f64);
        assert_eq!(msg.factual_positions[0].snapshot_ts_ms, 12345);
    }
    viz.abort();
}

#[tokio::test]
async fn every_publication_replaces_the_dynamic_duration_and_freezes_it_in_history() {
    let (_dir, state, _, _, _) = crate::web::tests::timeline_test_state(90);
    state
        .targets
        .install(catalog(), &state.position_archive)
        .unwrap();
    let http = Http::start(&state).await;
    // Unchanged quantity: each switch must still be archived, repeats must not.
    let sent = [json!(60), json!(5), json!(5), Value::Null, json!(1)];
    for minutes in &sent {
        let mut item = json!({"strategy_name":"alpha","targets":{"BTCUSDT":1}});
        if !minutes.is_null() {
            item["paced_twap_minutes"] = minutes.clone();
        }
        let response = http
            .post(&json!({"strategies":[item]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let saved = response.json::<Value>().await.unwrap();
        assert_eq!(saved["strategies"][0]["paced_twap_minutes"], *minutes);
    }
    state
        .targets
        .flush_archive(&state.position_archive)
        .await
        .unwrap();
    let archived: Vec<_> = state
        .position_archive
        .scan_from(0)
        .unwrap()
        .iter()
        .map(|m| m.strategy.paced_twap_minutes)
        .collect();
    assert_eq!(archived, [Some(60), Some(5), None, Some(1)]);
    let recovered = Targets::default();
    recovered
        .install(catalog(), &state.position_archive)
        .unwrap();
    assert_eq!(
        recovered.current("alpha").unwrap().paced_twap_minutes,
        Some(1)
    );
}
