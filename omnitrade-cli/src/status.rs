//! Live status snapshot for passive observers.
//!
//! `omnitrade live --status-file PATH` keeps a small JSON document up to date
//! while the loop runs. Observers (e.g. a dashboard) only read the file; there
//! is no socket and no control channel. Each write goes to `PATH.tmp` first and
//! is then renamed over `PATH`, so a reader never sees a half-written file.

use crate::live_loop::{gebuehr_in_abrechnung, split_symbol};
use omnitrade_core::Candle;
use omnitrade_exchange::FillDetails;
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Number of recent order events kept in the snapshot.
const MAX_ORDERS: usize = 20;

/// Number of recent closed candles kept in the snapshot (for charts).
const MAX_CANDLES: usize = 300;

/// Current version of the snapshot layout. Bump on incompatible changes.
pub const SCHEMA: u32 = 1;

/// One order attempt as seen by the live loop.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct OrderEvent {
    pub time_ms: u64,
    pub side: String,
    pub quantity: f64,
    pub price: f64,
    /// "filled", "placed" or "rejected".
    pub outcome: String,
    /// Rejection or exchange message, empty if accepted.
    pub detail: String,
    /// Durchschnittlicher Fillpreis, None wenn die Boerse keinen liefert.
    pub avg_price: Option<f64>,
    /// Gebuehr mit Vorzeichen (Kosten negativ), None ohne Ausfuehrungsdaten.
    pub fee: Option<f64>,
    pub fee_ccy: Option<String>,
}

/// One closed candle as written to the snapshot.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CandleRow {
    pub time_ms: u64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

/// The document written to the status file.
#[derive(Debug, Clone, Serialize)]
pub struct LiveStatus {
    pub schema: u32,
    /// "starting", "running", "stopped" or "error".
    pub state: String,
    pub exchange: String,
    pub symbol: String,
    pub network: String,
    pub script: String,
    pub initial_capital: f64,
    pub pid: u32,
    pub started_ms: u64,
    pub updated_ms: u64,
    pub candles_seen: u64,
    pub last_close: Option<f64>,
    pub last_candle_ms: Option<u64>,
    /// "buy", "sell" or "hold".
    pub last_signal: String,
    pub orders_placed: u64,
    pub orders_rejected: u64,
    /// Net quantity from accepted orders (buy positive, sell negative).
    pub net_quantity: f64,
    pub last_error: String,
    pub recent_orders: VecDeque<OrderEvent>,
    /// Last closed candles, oldest first (additive field, schema unchanged).
    pub recent_candles: VecDeque<CandleRow>,
    // Laufsummen aus den Ausfuehrungsdaten. Die Ringliste oben reicht dafuer
    // nicht (20 Eintraege). Additiv: Schema bleibt 1.
    /// Summe der gefuellten Kaufumsaetze in Quote.
    pub filled_buy_quote: f64,
    /// Summe der gefuellten Verkaufsumsaetze in Quote.
    pub filled_sell_quote: f64,
    /// Gefuellte Menge netto (Kauf positiv, Verkauf negativ).
    pub fill_net_quantity: f64,
    /// Gebuehren in Quote, Vorzeichen wie Boerse (Kosten negativ).
    pub fee_quote_net: f64,
    /// Gebuehren je Waehrung, wie abgezogen.
    pub fees_net_by_currency: BTreeMap<String, f64>,
    /// False, sobald eine Gebuehr nicht in Quote umgerechnet werden konnte
    /// oder einer Ausfuehrung die Gebuehrdaten fehlen.
    pub fee_quote_complete: bool,
    /// False, sobald eine nicht abgelehnte Order ohne Ausfuehrungsdaten ist.
    pub execution_data_complete: bool,
    /// Summe aus Abweichung (bps) mal Umsatz, fuer den gewichteten Mittelwert.
    pub slippage_bps_weighted_sum: f64,
    /// Summe der Umsaetze, Nenner des gewichteten Mittelwerts.
    pub slippage_weight: f64,
    /// Nachteil gegen den Entscheidungskurs in Quote (positiv = nachteilig).
    pub slippage_quote_total: f64,
    pub slippage_quote_complete: bool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Gebuehr in Quote bzw. Abrechnungswaehrung; `None`, wenn sie nicht bewertbar ist.
/// Dieselbe Regel wie im Laufeigenkapital, damit Anzeige und Bremse gleich rechnen.
fn fee_in_quote(symbol: &str, settle: Option<&str>, f: &FillDetails) -> Option<f64> {
    let (base, quote) = split_symbol(symbol)?;
    gebuehr_in_abrechnung(f, &base, &quote, settle)
}

/// Holds the snapshot and writes it to disk. Without a path it only tracks
/// state in memory, so the live loop needs no special casing.
pub struct StatusWriter {
    path: Option<PathBuf>,
    status: LiveStatus,
    /// Abrechnungswaehrung des Kontos bei Kontrakten (XPERP: Quote `USD`, Konto `USDC`).
    settle_ccy: Option<String>,
}

impl StatusWriter {
    pub fn new(
        path: Option<PathBuf>,
        exchange: &str,
        symbol: &str,
        network: &str,
        script: &str,
        initial_capital: f64,
    ) -> Self {
        let now = now_ms();
        Self {
            path,
            settle_ccy: None,
            status: LiveStatus {
                schema: SCHEMA,
                state: "starting".to_string(),
                exchange: exchange.to_string(),
                symbol: symbol.to_string(),
                network: network.to_string(),
                script: script.to_string(),
                initial_capital,
                pid: std::process::id(),
                started_ms: now,
                updated_ms: now,
                candles_seen: 0,
                last_close: None,
                last_candle_ms: None,
                last_signal: "hold".to_string(),
                orders_placed: 0,
                orders_rejected: 0,
                net_quantity: 0.0,
                last_error: String::new(),
                recent_orders: VecDeque::new(),
                recent_candles: VecDeque::new(),
                filled_buy_quote: 0.0,
                filled_sell_quote: 0.0,
                fill_net_quantity: 0.0,
                fee_quote_net: 0.0,
                fees_net_by_currency: BTreeMap::new(),
                fee_quote_complete: true,
                execution_data_complete: true,
                slippage_bps_weighted_sum: 0.0,
                slippage_weight: 0.0,
                slippage_quote_total: 0.0,
                slippage_quote_complete: true,
            },
        }
    }

    #[cfg(test)]
    pub fn status(&self) -> &LiveStatus {
        &self.status
    }

    /// Pfad der Statusdatei, falls eine geschrieben wird. Der Laufbestand liegt daneben.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn set_state(&mut self, state: &str) {
        self.status.state = state.to_string();
    }

    pub fn set_error(&mut self, message: &str) {
        self.status.state = "error".to_string();
        self.status.last_error = message.to_string();
    }

    pub fn record_candle(&mut self, candle: &Candle, signal: &str) {
        self.status.state = "running".to_string();
        self.status.candles_seen += 1;
        self.status.last_close = Some(candle.close);
        self.status.last_candle_ms = Some(candle.timestamp_ms);
        self.status.last_signal = signal.to_string();
        if self.status.recent_candles.len() == MAX_CANDLES {
            self.status.recent_candles.pop_front();
        }
        self.status.recent_candles.push_back(CandleRow {
            time_ms: candle.timestamp_ms,
            open: candle.open,
            high: candle.high,
            low: candle.low,
            close: candle.close,
            volume: candle.volume,
        });
    }

    /// Setzt die Nettoposition auf den Wert der BOERSE.
    ///
    /// Der eigene Zaehler in [`Self::record_order`] ist nur die Zwischenanzeige
    /// zwischen Auftrag und naechster Kerze: eine Position kann auch ohne diesen
    /// Lauf entstehen oder vergehen (Handschluss, Stop, zweiter Prozess). Die
    /// Boerse ist die Wahrheit, der Zaehler die Schaetzung.
    pub fn set_net_quantity(&mut self, quantity: f64) {
        self.status.net_quantity = quantity;
    }

    /// Abrechnungswaehrung fuer die Gebuehrensumme: eine Gebuehr in ihr zaehlt wie
    /// eine in der Quote des Symbols.
    pub fn set_settle_currency(&mut self, settle: Option<&str>) {
        self.settle_ccy = settle.map(str::to_string);
    }

    pub fn record_order(
        &mut self,
        side: &str,
        quantity: f64,
        price: f64,
        outcome: &str,
        detail: &str,
    ) {
        self.record_order_fill(side, quantity, price, outcome, detail, None);
    }

    /// Wie `record_order`, zusaetzlich mit den Ausfuehrungsdaten der Boerse.
    /// `price` ist der Entscheidungskurs (Referenz fuer die Slippage).
    pub fn record_order_fill(
        &mut self,
        side: &str,
        quantity: f64,
        price: f64,
        outcome: &str,
        detail: &str,
        fill: Option<&FillDetails>,
    ) {
        if outcome != "rejected" {
            match fill {
                Some(f) => self.book_fill(side, price, f),
                None => {
                    self.status.execution_data_complete = false;
                    self.status.fee_quote_complete = false;
                    self.status.slippage_quote_complete = false;
                }
            }
        }
        if outcome == "rejected" {
            self.status.orders_rejected += 1;
            self.status.last_error = detail.to_string();
        } else {
            self.status.orders_placed += 1;
            let sign = if side == "sell" { -1.0 } else { 1.0 };
            self.status.net_quantity += sign * quantity;
        }
        if self.status.recent_orders.len() == MAX_ORDERS {
            self.status.recent_orders.pop_front();
        }
        let (avg_price, fee, fee_ccy) = match fill {
            Some(f) => (Some(f.avg_price), Some(f.fee), Some(f.fee_ccy.clone())),
            None => (None, None, None),
        };
        self.status.recent_orders.push_back(OrderEvent {
            time_ms: now_ms(),
            side: side.to_string(),
            quantity,
            price,
            outcome: outcome.to_string(),
            detail: detail.to_string(),
            avg_price,
            fee,
            fee_ccy,
        });
    }

    /// Bucht eine Ausfuehrung in die Laufsummen: Umsatz, Gebuehr, Slippage.
    fn book_fill(&mut self, side: &str, ref_price: f64, f: &FillDetails) {
        let buy = side != "sell";
        let notional = f.avg_price * f.filled;
        let fee_quote = fee_in_quote(&self.status.symbol, self.settle_ccy.as_deref(), f);
        let s = &mut self.status;
        if buy {
            s.filled_buy_quote += notional;
            s.fill_net_quantity += f.filled;
        } else {
            s.filled_sell_quote += notional;
            s.fill_net_quantity -= f.filled;
        }

        if f.fee != 0.0 {
            *s.fees_net_by_currency
                .entry(f.fee_ccy.clone())
                .or_insert(0.0) += f.fee;
            match fee_quote {
                Some(fee) => s.fee_quote_net += fee,
                None => s.fee_quote_complete = false,
            }
        }

        if ref_price > 0.0 {
            // Positiv = nachteilig: Kauf teurer als Referenz, Verkauf billiger.
            let adverse_quote = if buy {
                (f.avg_price - ref_price) * f.filled
            } else {
                (ref_price - f.avg_price) * f.filled
            };
            s.slippage_bps_weighted_sum +=
                adverse_quote / (ref_price * f.filled) * 10_000.0 * notional;
            s.slippage_weight += notional;
            s.slippage_quote_total += adverse_quote;
        } else {
            s.slippage_quote_complete = false;
        }
    }

    /// Writes the snapshot atomically. A failing write must never stop
    /// trading, so callers log the error and carry on.
    pub fn flush(&mut self) -> io::Result<()> {
        self.status.updated_ms = now_ms();
        let Some(path) = &self.path else {
            return Ok(());
        };
        write_atomic(path, &self.status)
    }
}

fn write_atomic(path: &Path, status: &LiveStatus) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_vec_pretty(status).map_err(io::Error::other)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, json)?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;
