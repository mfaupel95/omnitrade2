//! Tests fuer den Status-Snapshot.

use super::*;

fn temp_path(name: &str) -> PathBuf {
    std::env::temp_dir()
        .join(format!("omnitrade-status-{}-{}", std::process::id(), name))
        .join("live.json")
}

#[test]
fn test_flush_writes_readable_json() {
    let path = temp_path("flush");
    let mut w = StatusWriter::new(
        Some(path.clone()),
        "okx",
        "BTCUSDT",
        "testnet",
        "s.omni",
        1000.0,
    );
    w.record_candle(
        &Candle::new(1_700_000_000_000, 59900.0, 60100.0, 59800.0, 60000.0, 2.5),
        "buy",
    );
    w.record_order("buy", 1.0, 60000.0, "filled", "");
    w.flush().unwrap();

    let text = fs::read_to_string(&path).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["schema"], SCHEMA);
    assert_eq!(value["state"], "running");
    assert_eq!(value["symbol"], "BTCUSDT");
    assert_eq!(value["exchange"], "okx");
    assert_eq!(value["candles_seen"], 1);
    assert_eq!(value["orders_placed"], 1);
    assert_eq!(value["net_quantity"], 1.0);
    assert_eq!(value["recent_orders"][0]["outcome"], "filled");
    assert_eq!(value["recent_candles"][0]["close"], 60000.0);
    assert_eq!(value["recent_candles"][0]["time_ms"], 1_700_000_000_000u64);
    assert!(!path.with_extension("json.tmp").exists());
    fs::remove_dir_all(path.parent().unwrap()).ok();
}

#[test]
fn test_rejections_count_separately_and_keep_position() {
    let mut w = StatusWriter::new(None, "okx", "BTCUSDT", "testnet", "s.omni", 1000.0);
    w.record_order("sell", 2.0, 100.0, "filled", "");
    w.record_order("buy", 1.0, 100.0, "rejected", "max position");
    let s = w.status();
    assert_eq!(s.orders_placed, 1);
    assert_eq!(s.orders_rejected, 1);
    assert_eq!(s.net_quantity, -2.0);
    assert_eq!(s.last_error, "max position");
}

#[test]
fn test_recent_orders_are_capped() {
    let mut w = StatusWriter::new(None, "okx", "BTCUSDT", "testnet", "s.omni", 1000.0);
    for i in 0..(MAX_ORDERS + 5) {
        w.record_order("buy", 1.0, i as f64, "filled", "");
    }
    let s = w.status();
    assert_eq!(s.recent_orders.len(), MAX_ORDERS);
    assert_eq!(s.recent_orders.front().unwrap().price, 5.0);
}

#[test]
fn test_recent_candles_are_capped() {
    let mut w = StatusWriter::new(None, "okx", "BTCUSDT", "testnet", "s.omni", 500.0);
    for i in 0..(MAX_CANDLES + 5) {
        let p = i as f64;
        w.record_candle(&Candle::new(i as u64, p, p, p, p, 1.0), "hold");
    }
    let s = w.status();
    assert_eq!(s.recent_candles.len(), MAX_CANDLES);
    assert_eq!(s.recent_candles.front().unwrap().time_ms, 5);
}

#[test]
fn test_without_path_flush_is_noop() {
    let mut w = StatusWriter::new(None, "okx", "BTCUSDT", "testnet", "s.omni", 1000.0);
    assert!(w.flush().is_ok());
}

fn fill(filled: f64, avg: f64, fee: f64, ccy: &str) -> FillDetails {
    FillDetails {
        filled,
        avg_price: avg,
        fee,
        fee_ccy: ccy.to_string(),
    }
}

#[test]
fn test_fills_book_quote_fees_and_slippage() {
    let mut w = StatusWriter::new(None, "okx", "BTC-USDC", "testnet", "s.omni", 1000.0);
    // Kauf 1 BTC, Fill 101 bei Referenz 100, Gebuehr in USDC.
    w.record_order_fill(
        "buy",
        1.0,
        100.0,
        "placed",
        "",
        Some(&fill(1.0, 101.0, -0.001, "USDC")),
    );
    // Verkauf 0,5 BTC, Fill 99 bei Referenz 100, Gebuehr in der Basis BTC.
    w.record_order_fill(
        "sell",
        0.5,
        100.0,
        "placed",
        "",
        Some(&fill(0.5, 99.0, -0.0005, "BTC")),
    );
    let s = w.status();
    assert!((s.filled_buy_quote - 101.0).abs() < 1e-9);
    assert!((s.filled_sell_quote - 49.5).abs() < 1e-9);
    assert!((s.fill_net_quantity - 0.5).abs() < 1e-9);
    assert!((s.fee_quote_net - (-0.001 - 0.0005 * 99.0)).abs() < 1e-9);
    assert!(s.fee_quote_complete);
    assert!(s.execution_data_complete);
    assert!((s.fees_net_by_currency["BTC"] + 0.0005).abs() < 1e-12);
    assert!((s.fees_net_by_currency["USDC"] + 0.001).abs() < 1e-12);
    // Beide Seiten 100 bps nachteilig, gewichtet also 100 bps.
    let bps = s.slippage_bps_weighted_sum / s.slippage_weight;
    assert!((bps - 100.0).abs() < 1e-6, "bps {bps}");
    assert!((s.slippage_quote_total - 1.5).abs() < 1e-9);
    assert!(s.slippage_quote_complete);
    assert_eq!(s.recent_orders[0].avg_price, Some(101.0));
    assert_eq!(s.recent_orders[0].fee_ccy.as_deref(), Some("USDC"));
}

#[test]
fn test_missing_fill_marks_incomplete() {
    let mut w = StatusWriter::new(None, "okx", "BTC-USDC", "testnet", "s.omni", 1000.0);
    w.record_order_fill("buy", 1.0, 100.0, "placed", "", None);
    let s = w.status();
    assert!(!s.execution_data_complete);
    assert!(!s.fee_quote_complete);
    assert!(!s.slippage_quote_complete);
    assert_eq!(s.recent_orders[0].avg_price, None);
}

#[test]
fn test_rejected_order_keeps_completeness() {
    let mut w = StatusWriter::new(None, "okx", "BTC-USDC", "testnet", "s.omni", 1000.0);
    w.record_order_fill("buy", 1.0, 100.0, "rejected", "limit", None);
    let s = w.status();
    assert!(s.execution_data_complete);
    assert!(s.fee_quote_complete);
}

#[test]
fn test_unknown_fee_currency_is_incomplete() {
    let mut w = StatusWriter::new(None, "okx", "BTC-USDC", "testnet", "s.omni", 1000.0);
    w.record_order_fill(
        "buy",
        1.0,
        100.0,
        "placed",
        "",
        Some(&fill(1.0, 100.0, -0.1, "OKB")),
    );
    let s = w.status();
    assert!(!s.fee_quote_complete);
    assert_eq!(s.fee_quote_net, 0.0);
    assert!((s.fees_net_by_currency["OKB"] + 0.1).abs() < 1e-12);
}

#[test]
fn test_error_sets_state() {
    let mut w = StatusWriter::new(None, "okx", "BTCUSDT", "testnet", "s.omni", 1000.0);
    w.set_error("ws closed");
    assert_eq!(w.status().state, "error");
    assert_eq!(w.status().last_error, "ws closed");
}

#[test]
fn test_xperp_fee_in_settle_currency_counts_as_quote() {
    // XPERP: Quote des Symbols ist USD, das Konto rechnet in USDC ab (Testnet 16.11.2026).
    let mut w = StatusWriter::new(
        None,
        "okx",
        "ETH-USD_UM_XPERP-310328",
        "testnet",
        "s.omni",
        200.0,
    );
    w.set_settle_currency(Some("USDC"));
    w.record_order_fill(
        "buy",
        0.01,
        1832.92,
        "placed",
        "",
        Some(&fill(0.01, 1832.77, -0.00916385, "USDC")),
    );
    let s = w.status();
    assert!((s.fee_quote_net + 0.00916385).abs() < 1e-12);
    assert!(s.fee_quote_complete);
    assert!((s.fill_net_quantity - 0.01).abs() < 1e-12);
    assert!((s.filled_buy_quote - 18.3277).abs() < 1e-9);
}

#[test]
fn test_xperp_fee_without_settle_currency_stays_incomplete() {
    let mut w = StatusWriter::new(
        None,
        "okx",
        "ETH-USD_UM_XPERP-310328",
        "testnet",
        "s.omni",
        200.0,
    );
    w.record_order_fill(
        "buy",
        0.01,
        1832.92,
        "placed",
        "",
        Some(&fill(0.01, 1832.77, -0.00916385, "USDC")),
    );
    assert!(!w.status().fee_quote_complete);
    assert_eq!(w.status().fee_quote_net, 0.0);
}
