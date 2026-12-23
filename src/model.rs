use anyhow::{Context, Result, anyhow, bail};

mod extension;
pub use extension::{EXTENSION_MAGIC, PositionEffect, RecordExtension};

pub const UNIFORM_ORDERS_CF: &str = "uniform_orders";
pub const TRADE_UPDATES_CF: &str = "trade_updates";
pub const TRADE_UPDATES_UNMATCHED_CF: &str = "trade_updates_unmatched";
pub const ORDER_UPDATES_CF: &str = "order_updates";
pub const ORDER_UPDATES_UNMATCHED_CF: &str = "order_updates_unmatched";
const SIGNAL_BBO_LEG_BINARY_LEN: usize = 41;
const SIGNAL_BBO_BINARY_LEN: usize = 83;
const UNIFORM_ORDER_TAIL_BINARY_LEN: usize = SIGNAL_BBO_BINARY_LEN + 1;
const MAX_UNIFORM_PROVENANCE_BYTES: usize = 64 * 1024;

#[derive(serde::Deserialize)]
struct UniformProvenance {
    logical_record_key: String,
    original_received_at_us: i64,
    #[serde(default)]
    legacy_role_absent: bool,
    #[serde(default)]
    legacy_report_role: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FillLiquidity {
    Unknown,
    Maker,
    Taker,
}

impl FillLiquidity {
    fn decode(code: u8) -> Result<Self> {
        match code {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Maker),
            2 => Ok(Self::Taker),
            _ => bail!("invalid uniform fill_liquidity: {code}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UniformOrderEvent {
    pub record_key: String,
    pub event_ts_us: i64,
    pub recv_ts_us: i64,
    pub symbol: String,
    pub create_ts_us: i64,
    pub update_ts_us: i64,
    pub signal_ts_us: i64,
    pub submit_ts_us: i64,
    pub local_ts_us: i64,
    pub market_ts_us: i64,
    pub client_order_id: i64,
    pub venue_code: i16,
    pub venue: String,
    pub order_type_code: i16,
    pub order_type: String,
    pub side_code: i16,
    pub side: String,
    pub price: f64,
    pub price_offset: f64,
    pub amount_initial: f64,
    pub amount_update: f64,
    pub status_code: i16,
    pub status: String,
    pub from_key: Vec<u8>,
    pub from_key_text: String,
    pub bbo_spread: String,
    pub signal_open: Option<SignalBboLeg>,
    pub signal_hedge: Option<SignalBboLeg>,
    /// None only for historical records without the field; explicit Unknown
    /// must not be inferred as Maker from LIMIT order type.
    pub fill_liquidity: Option<FillLiquidity>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SignalBboLeg {
    pub venue_code: i16,
    pub ts_us: i64,
    pub bid_price: f64,
    pub bid_quantity: f64,
    pub ask_price: f64,
    pub ask_quantity: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TradeUpdateEvent {
    pub record_key: String,
    pub record_ts_us: i64,
    pub recv_ts_us: i64,
    pub event_ts_us: i64,
    pub trade_ts_us: i64,
    pub symbol: String,
    pub order_id: i64,
    pub client_order_id: i64,
    pub side_code: i16,
    pub price: f64,
    pub is_maker: bool,
    pub venue_code: i16,
    pub cumulative_filled_quantity: f64,
    pub status_code: Option<i16>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderUpdateEvent {
    pub record_key: String,
    pub record_ts_us: i64,
    pub recv_ts_us: i64,
    pub event_ts_us: i64,
    pub symbol: String,
    pub order_id: i64,
    pub client_order_id: i64,
    pub client_order_id_text: Option<String>,
    pub side_code: i16,
    pub order_type_code: i16,
    pub time_in_force_code: i16,
    pub price: f64,
    pub quantity: f64,
    pub cumulative_filled_quantity: f64,
    pub status_code: i16,
    pub raw_status: String,
    pub execution_type_code: i16,
    pub raw_execution_type: String,
    pub venue_code: i16,
}

pub fn decode_trade_update(key: &[u8], payload: &[u8]) -> Result<TradeUpdateEvent> {
    let (event, extension) = decode_trade_update_record(key, payload)?;
    if extension.is_some_and(|extension| !is_legacy_crypto_fill_extension(&extension)) {
        bail!("crypto trade update payload carries a domestic record extension");
    }
    Ok(event)
}

/// Exec builds from 2026-11-26 until the fix stored OKX `fillSz` as an extension
/// holding only `last_filled_quantity` on crypto trade updates. That fact is
/// redundant with the cumulative quantity, so those records stay readable.
fn is_legacy_crypto_fill_extension(extension: &RecordExtension) -> bool {
    extension.last_filled_quantity.is_some()
        && *extension
            == RecordExtension {
                last_filled_quantity: extension.last_filled_quantity,
                ..RecordExtension::default()
            }
}

/// Domestic trade update: the crypto layout followed by the record extension.
pub fn decode_native_trade_update(
    key: &[u8],
    payload: &[u8],
) -> Result<(TradeUpdateEvent, RecordExtension)> {
    let (event, extension) = decode_trade_update_record(key, payload)?;
    Ok((
        event,
        extension.context("domestic trade update lacks its record extension")?,
    ))
}

fn decode_trade_update_record(
    key: &[u8],
    payload: &[u8],
) -> Result<(TradeUpdateEvent, Option<RecordExtension>)> {
    let (record_key, record_ts_us) = decode_timestamp_key(key, "trade update")?;
    let mut decoder = Decoder::new(payload);
    let event = TradeUpdateEvent {
        record_key,
        record_ts_us,
        recv_ts_us: decoder.i64("recv_ts_us")?,
        event_ts_us: decoder.i64("event_time")?,
        trade_ts_us: decoder.i64("trade_time")?,
        symbol: decoder.string("symbol")?,
        order_id: decoder.i64("order_id")?,
        client_order_id: decoder.i64("client_order_id")?,
        side_code: i16::from(decoder.u8("side")?),
        price: decoder.f64("price")?,
        is_maker: decoder.u8("is_maker")? != 0,
        venue_code: i16::from(decoder.u8("venue")?),
        cumulative_filled_quantity: decoder.f64("cumulative_filled_quantity")?,
        status_code: match decoder.u8("status_present")? {
            0 => None,
            1 => Some(i16::from(decoder.u8("status")?)),
            value => bail!("trade update has invalid status-present flag {value}"),
        },
    };
    let extension = extension::starts(&decoder)
        .then(|| extension::read(&mut decoder))
        .transpose()?;
    if decoder.remaining() != 0 {
        bail!(
            "trade update payload has {} trailing bytes",
            decoder.remaining()
        );
    }
    Ok((event, extension))
}

pub fn decode_order_update(key: &[u8], payload: &[u8]) -> Result<OrderUpdateEvent> {
    let (record_key, record_ts_us) = decode_timestamp_key(key, "order update")?;
    let mut decoder = Decoder::new(payload);
    let event = OrderUpdateEvent {
        record_key,
        record_ts_us,
        recv_ts_us: decoder.i64("recv_ts_us")?,
        event_ts_us: decoder.i64("event_time")?,
        symbol: decoder.string("symbol")?,
        order_id: decoder.i64("order_id")?,
        client_order_id: decoder.i64("client_order_id")?,
        client_order_id_text: decoder.optional_string("client_order_id_str")?,
        side_code: i16::from(decoder.u8("side")?),
        order_type_code: i16::from(decoder.u8("order_type")?),
        time_in_force_code: i16::from(decoder.u8("time_in_force")?),
        price: decoder.f64("price")?,
        quantity: decoder.f64("quantity")?,
        cumulative_filled_quantity: decoder.f64("cumulative_filled_quantity")?,
        status_code: i16::from(decoder.u8("status")?),
        raw_status: decoder.string("raw_status")?,
        execution_type_code: i16::from(decoder.u8("execution_type")?),
        raw_execution_type: decoder.string("raw_execution_type")?,
        venue_code: i16::from(decoder.u8("venue")?),
    };
    if decoder.remaining() != 0 {
        bail!(
            "order update payload has {} trailing bytes",
            decoder.remaining()
        );
    }
    Ok(event)
}

fn decode_timestamp_key(key: &[u8], kind: &str) -> Result<(String, i64)> {
    let record_key = std::str::from_utf8(key)
        .with_context(|| format!("{kind} key is not UTF-8"))?
        .to_string();
    if record_key.len() != 20 || !record_key.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("{kind} key is not a 20-digit timestamp: {record_key:?}");
    }
    let record_ts_us = record_key
        .parse::<i64>()
        .with_context(|| format!("{kind} key exceeds i64"))?;
    Ok((record_key, record_ts_us))
}

pub fn decode_uniform_order(key: &[u8], payload: &[u8]) -> Result<UniformOrderEvent> {
    let (event, extension) = decode_uniform_record(key, payload)?;
    if extension.is_some() {
        bail!("crypto uniform order payload carries a domestic record extension");
    }
    Ok(event)
}

/// Domestic uniform order: the stored crypto layout (empty BBO spread, absent
/// signal BBO, fill role) followed by the record extension instead of provenance.
pub fn decode_native_uniform_order(
    key: &[u8],
    payload: &[u8],
) -> Result<(UniformOrderEvent, RecordExtension)> {
    let (event, extension) = decode_uniform_record(key, payload)?;
    Ok((
        event,
        extension.context("domestic uniform order lacks its record extension")?,
    ))
}

fn decode_uniform_record(
    key: &[u8],
    payload: &[u8],
) -> Result<(UniformOrderEvent, Option<RecordExtension>)> {
    let mut record_key = std::str::from_utf8(key)
        .context("uniform order key is not UTF-8")?
        .to_string();
    if record_key.len() != 20 || !record_key.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("uniform order key is not a 20-digit timestamp: {record_key:?}");
    }
    let mut event_ts_us = record_key
        .parse::<i64>()
        .context("uniform order key exceeds PostgreSQL bigint")?;

    let mut decoder = Decoder::new(payload);
    let recv_ts_us = decoder.i64("recv_ts_us")?;
    let symbol_len = usize::from(decoder.u16("symbol_len")?);
    let symbol = decoder.lossy_string(symbol_len, "symbol")?;
    let create_ts_us = decoder.i64("create_ts")?;
    let update_ts_us = decoder.i64("update_ts")?;
    let signal_ts_us = decoder.i64("signal_ts")?;
    let submit_ts_us = decoder.i64("submit_ts")?;
    let local_ts_us = decoder.i64("local_ts")?;
    let market_ts_us = decoder.i64("mkt_ts")?;
    let client_order_id = decoder.i64("client_order_id")?;
    let venue_raw = decoder.u8("venue")?;
    let order_type_raw = decoder.u8("order_type")?;
    let side_raw = decoder.u8("side")?;
    let price = decoder.f64("price")?;
    let price_offset = decoder.f64("price_offset")?;
    let amount_initial = decoder.f64("amount_init")?;
    let amount_update = decoder.f64("amount_update")?;
    let status_raw = decoder.u8("status")?;
    let from_key_len = decoder.u32("from_key_len")? as usize;
    let from_key = decoder.bytes(from_key_len, "from_key")?.to_vec();
    let from_key_text = String::from_utf8_lossy(&from_key).into_owned();
    crate::nav::paced::decode(&from_key_text, amount_update, Some(amount_initial))?;

    let bbo_spread = if decoder.remaining() == 0 {
        String::new()
    } else {
        let length = usize::from(decoder.u16("bbo_spread_len")?);
        decoder.lossy_string(length, "bbo_spread")?
    };

    let (signal_open, signal_hedge) = match decoder.remaining() {
        0 => (None, None),
        remaining
            if remaining == SIGNAL_BBO_BINARY_LEN || remaining >= UNIFORM_ORDER_TAIL_BINARY_LEN =>
        {
            decode_signal_bbo(decoder.bytes(SIGNAL_BBO_BINARY_LEN, "signal_bbo")?)?
        }
        remaining => {
            bail!(
                "uniform order tail must contain signal_bbo and optional fill_liquidity, got {remaining} bytes"
            )
        }
    };
    let mut fill_liquidity = if decoder.remaining() >= 1 {
        Some(FillLiquidity::decode(decoder.u8("fill_liquidity")?)?)
    } else {
        None
    };
    let extension = if fill_liquidity.is_some() && extension::starts(&decoder) {
        Some(extension::read(&mut decoder)?)
    } else {
        None
    };
    if extension.is_none() && decoder.remaining() != 0 {
        let size = decoder.u32("uniform provenance size")? as usize;
        anyhow::ensure!(
            (1..=MAX_UNIFORM_PROVENANCE_BYTES).contains(&size),
            "invalid uniform provenance length"
        );
        let provenance: UniformProvenance =
            serde_json::from_slice(decoder.bytes(size, "uniform provenance")?)?;
        anyhow::ensure!(
            !provenance.logical_record_key.is_empty() && provenance.original_received_at_us > 0,
            "invalid uniform provenance identity"
        );
        let report = provenance
            .legacy_report_role
            .map(FillLiquidity::decode)
            .transpose()?;
        if provenance.legacy_role_absent {
            fill_liquidity = Some(report.unwrap_or(FillLiquidity::Unknown));
        }
        record_key = provenance.logical_record_key;
        event_ts_us = provenance.original_received_at_us;
    }
    if decoder.remaining() != 0 {
        bail!(
            "uniform order payload has {} trailing bytes",
            decoder.remaining()
        );
    }

    let event = UniformOrderEvent {
        record_key,
        event_ts_us,
        recv_ts_us,
        symbol,
        create_ts_us,
        update_ts_us,
        signal_ts_us,
        submit_ts_us,
        local_ts_us,
        market_ts_us,
        client_order_id,
        venue_code: i16::from(venue_raw),
        venue: venue_name(venue_raw),
        order_type_code: i16::from(order_type_raw),
        order_type: order_type_name(order_type_raw),
        side_code: i16::from(side_raw),
        side: side_name(side_raw),
        price,
        price_offset,
        amount_initial,
        amount_update,
        status_code: i16::from(status_raw),
        status: status_name(status_raw),
        from_key,
        from_key_text,
        bbo_spread,
        signal_open,
        signal_hedge,
        fill_liquidity,
    };
    Ok((event, extension))
}

fn decode_signal_bbo(raw: &[u8]) -> Result<(Option<SignalBboLeg>, Option<SignalBboLeg>)> {
    let mask = raw[0];
    if mask & !0b11 != 0 {
        bail!("invalid signal_bbo presence mask: {mask}");
    }
    let open = decode_signal_leg(&raw[1..1 + SIGNAL_BBO_LEG_BINARY_LEN], mask & 1 != 0)?;
    let hedge = decode_signal_leg(&raw[1 + SIGNAL_BBO_LEG_BINARY_LEN..], mask & 2 != 0)?;
    Ok((open, hedge))
}

fn decode_signal_leg(raw: &[u8], present: bool) -> Result<Option<SignalBboLeg>> {
    if !present {
        return Ok(None);
    }
    if raw.len() != SIGNAL_BBO_LEG_BINARY_LEN {
        bail!("invalid signal_bbo leg length: {}", raw.len());
    }
    Ok(Some(SignalBboLeg {
        venue_code: i16::from(raw[0]),
        ts_us: i64::from_le_bytes(raw[1..9].try_into()?),
        bid_price: f64::from_le_bytes(raw[9..17].try_into()?),
        bid_quantity: f64::from_le_bytes(raw[17..25].try_into()?),
        ask_price: f64::from_le_bytes(raw[25..33].try_into()?),
        ask_quantity: f64::from_le_bytes(raw[33..41].try_into()?),
    }))
}

struct Decoder<'a> {
    input: &'a [u8],
    offset: usize,
}

impl<'a> Decoder<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self { input, offset: 0 }
    }

    fn remaining(&self) -> usize {
        self.input.len().saturating_sub(self.offset)
    }

    fn bytes(&mut self, length: usize, field: &str) -> Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(length)
            .ok_or_else(|| anyhow!("{field} length overflow"))?;
        let value = self.input.get(self.offset..end).ok_or_else(|| {
            anyhow!(
                "payload too short for {field}: need {length}, have {}",
                self.remaining()
            )
        })?;
        self.offset = end;
        Ok(value)
    }

    fn lossy_string(&mut self, length: usize, field: &str) -> Result<String> {
        Ok(String::from_utf8_lossy(self.bytes(length, field)?).into_owned())
    }

    fn string(&mut self, field: &str) -> Result<String> {
        let length = self.u32(&format!("{field}_len"))? as usize;
        self.lossy_string(length, field)
    }

    fn optional_string(&mut self, field: &str) -> Result<Option<String>> {
        match self.u8(&format!("{field}_present"))? {
            0 => Ok(None),
            1 => self.string(field).map(Some),
            value => bail!("{field} has invalid present flag {value}"),
        }
    }

    fn u8(&mut self, field: &str) -> Result<u8> {
        Ok(self.bytes(1, field)?[0])
    }

    fn u16(&mut self, field: &str) -> Result<u16> {
        Ok(u16::from_le_bytes(self.bytes(2, field)?.try_into()?))
    }

    fn u32(&mut self, field: &str) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(4, field)?.try_into()?))
    }

    fn i64(&mut self, field: &str) -> Result<i64> {
        Ok(i64::from_le_bytes(self.bytes(8, field)?.try_into()?))
    }

    fn f64(&mut self, field: &str) -> Result<f64> {
        Ok(f64::from_le_bytes(self.bytes(8, field)?.try_into()?))
    }
}

pub fn venue_name(value: u8) -> String {
    venue_label(value).into_owned()
}

/// Known venue names borrow static text, so compact events can store the code only.
pub(crate) fn venue_label(value: u8) -> std::borrow::Cow<'static, str> {
    match value {
        0 => "BinanceMargin",
        1 => "BinanceFutures",
        2 => "OkexMargin",
        3 => "OkexFutures",
        4 => "BybitMargin",
        5 => "BybitFutures",
        6 => "BitgetMargin",
        7 => "BitgetFutures",
        8 => "GateMargin",
        9 => "GateFutures",
        10 => "AsterMargin",
        11 => "AsterFutures",
        12 => "HyperliquidMargin",
        13 => "HyperliquidFutures",
        14 => "BinanceCoinFutures",
        15 => "BitgetCoinFutures",
        64 => "CffexFutures",
        65 => "ShfeFutures",
        66 => "IneFutures",
        67 => "DceFutures",
        68 => "CzceFutures",
        69 => "GfexFutures",
        _ => return format!("UNKNOWN({value})").into(),
    }
    .into()
}

/// `order_type_code` used by Exec for synthetic fills booked by the internal
/// position cross between BatchExec strategies sharing one account position.
/// No exchange order exists for these fills.
pub(crate) const INTERNAL_CROSS_ORDER_TYPE_CODE: i16 = 2;

fn order_type_name(value: u8) -> String {
    match value {
        1 => "LIMIT",
        2 => "INTERNAL_CROSS",
        3 => "MARKET",
        4 => "STOP_LOSS",
        5 => "STOP_LOSS_LIMIT",
        6 => "TAKE_PROFIT",
        7 => "TAKE_PROFIT_LIMIT",
        8 => "STOP_MARKET",
        9 => "TAKE_PROFIT_MARKET",
        _ => return format!("UNKNOWN({value})"),
    }
    .to_string()
}

fn side_name(value: u8) -> String {
    match value {
        1 => "BUY".to_string(),
        2 => "SELL".to_string(),
        _ => format!("UNKNOWN({value})"),
    }
}

fn status_name(value: u8) -> String {
    match value {
        1 => "NEW",
        2 => "PARTIALLY_FILLED",
        3 => "FILLED",
        4 => "CANCELED",
        5 => "EXPIRED",
        6 => "EXPIRED_IN_MATCH",
        _ => return format!("UNKNOWN({value})"),
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_leg(out: &mut Vec<u8>, venue: u8, ts: i64, prices: [f64; 4]) {
        out.push(venue);
        out.extend_from_slice(&ts.to_le_bytes());
        for value in prices {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }

    fn fixture() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&1_000_i64.to_le_bytes());
        out.extend_from_slice(&7_u16.to_le_bytes());
        out.extend_from_slice(b"BTCUSDT");
        for value in [10_i64, 11, 12, 13, 14, 15, 16] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&[1, 1, 2]);
        for value in [100.0_f64, 0.1, 2.0, 0.5] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.push(3);
        out.extend_from_slice(&4_u32.to_le_bytes());
        out.extend_from_slice(b"open");
        out.extend_from_slice(&3_u16.to_le_bytes());
        out.extend_from_slice(b"bbo");
        out.push(0b11);
        push_leg(&mut out, 1, 20, [99.0, 1.0, 100.0, 2.0]);
        push_leg(&mut out, 0, 21, [98.0, 3.0, 101.0, 4.0]);
        out
    }

    #[test]
    fn decodes_v2_uniform_order_with_bbo() {
        let event = decode_uniform_order(b"00000000000000001000", &fixture()).unwrap();
        assert_eq!(event.event_ts_us, 1_000);
        assert_eq!(event.symbol, "BTCUSDT");
        assert_eq!(event.client_order_id, 16);
        assert_eq!(event.venue, "BinanceFutures");
        assert_eq!(event.side, "SELL");
        assert_eq!(event.status, "FILLED");
        assert_eq!(event.from_key, b"open");
        assert_eq!(event.bbo_spread, "bbo");
        assert_eq!(event.signal_open.unwrap().bid_price, 99.0);
        assert_eq!(event.signal_hedge.unwrap().ask_quantity, 4.0);
    }

    #[test]
    fn rejects_non_timestamp_key() {
        let error = decode_uniform_order(b"bad", &fixture()).unwrap_err();
        assert!(error.to_string().contains("20-digit"));
    }

    #[test]
    fn decodes_historical_record_without_optional_bbo_tail() {
        let mut payload = fixture();
        payload.truncate(payload.len() - (2 + 3 + SIGNAL_BBO_BINARY_LEN));
        let event = decode_uniform_order(b"00000000000000001000", &payload).unwrap();
        assert_eq!(event.from_key, b"open");
        assert!(event.bbo_spread.is_empty());
        assert!(event.signal_open.is_none());
        assert!(event.signal_hedge.is_none());
    }

    #[test]
    fn decodes_factual_fill_role_and_rejects_invalid_or_truncated_tail() {
        for (code, expected) in [
            (0, FillLiquidity::Unknown),
            (1, FillLiquidity::Maker),
            (2, FillLiquidity::Taker),
        ] {
            let mut payload = fixture();
            payload.push(code);
            let event = decode_uniform_order(b"00000000000000001000", &payload).unwrap();
            assert_eq!(event.fill_liquidity, Some(expected));
            assert_eq!(event.amount_update, 0.5);
            assert_eq!(event.signal_open.unwrap().bid_price, 99.0);
        }
        assert_eq!(
            decode_uniform_order(b"00000000000000001000", &fixture())
                .unwrap()
                .fill_liquidity,
            None
        );
        let mut invalid = fixture();
        invalid.push(3);
        assert!(decode_uniform_order(b"00000000000000001000", &invalid).is_err());
        invalid.extend_from_slice(&[0]);
        assert!(decode_uniform_order(b"00000000000000001000", &invalid).is_err());
        let mut truncated = fixture();
        truncated.pop();
        assert!(decode_uniform_order(b"00000000000000001000", &truncated).is_err());
    }

    fn trade_fixture() -> Vec<u8> {
        let mut out = Vec::new();
        for value in [1_000_i64, 1_001, 1_002] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&6_u32.to_le_bytes());
        out.extend_from_slice(b"rb2701");
        out.extend_from_slice(&1234_i64.to_le_bytes());
        out.extend_from_slice(&77_i64.to_le_bytes());
        out.push(2);
        out.extend_from_slice(&3100.0_f64.to_le_bytes());
        out.extend_from_slice(&[0, 65]);
        out.extend_from_slice(&2.0_f64.to_le_bytes());
        out.extend_from_slice(&[1, 3]);
        out
    }

    fn domestic_extension() -> RecordExtension {
        RecordExtension {
            position_effect: Some(PositionEffect::CloseToday),
            trading_day: Some("20261120".into()),
            trade_id: Some("  123456".into()),
            last_filled_quantity: Some(2.0),
            commission: Some(3.25),
            client_order_text: Some("ctp:1:2/17".into()),
        }
    }

    #[test]
    fn domestic_extension_follows_both_layouts_and_crypto_decoders_reject_it() {
        let key = b"00000000000000001000";
        let mut uniform = fixture();
        uniform.push(0);
        domestic_extension().encode(&mut uniform);
        let (event, extension) = decode_native_uniform_order(key, &uniform).unwrap();
        assert_eq!(extension, domestic_extension());
        assert_eq!(event.fill_liquidity, Some(FillLiquidity::Unknown));
        assert_eq!(event.record_key, "00000000000000001000");
        assert!(decode_uniform_order(key, &uniform).is_err());
        let mut crypto = fixture();
        crypto.push(0);
        assert!(decode_native_uniform_order(key, &crypto).is_err());
        assert!(decode_uniform_order(key, &crypto).is_ok());

        let mut trade = trade_fixture();
        assert_eq!(decode_trade_update(key, &trade).unwrap().venue_code, 65);
        assert!(decode_native_trade_update(key, &trade).is_err());
        let partial = RecordExtension {
            trade_id: Some("9".into()),
            ..Default::default()
        };
        partial.encode(&mut trade);
        let (event, extension) = decode_native_trade_update(key, &trade).unwrap();
        assert_eq!(extension, partial);
        assert_eq!(event.status_code, Some(3));
        assert!(decode_trade_update(key, &trade).is_err());
        trade.push(0);
        assert!(decode_native_trade_update(key, &trade).is_err());
        let mut unknown = trade_fixture();
        unknown.extend_from_slice(&EXTENSION_MAGIC.to_le_bytes());
        unknown.push(1 << 6);
        assert!(decode_native_trade_update(key, &unknown).is_err());
        assert_eq!(venue_name(67), "DceFutures");
    }

    #[test]
    fn crypto_decoder_accepts_legacy_okx_fill_size_tail_only() {
        let key = b"00000000000000001000";
        let mut trade = trade_fixture();
        RecordExtension {
            last_filled_quantity: Some(2.2),
            ..Default::default()
        }
        .encode(&mut trade);
        assert_eq!(decode_trade_update(key, &trade).unwrap().venue_code, 65);

        let mut domestic = trade_fixture();
        RecordExtension {
            last_filled_quantity: Some(2.2),
            trade_id: Some("9".into()),
            ..Default::default()
        }
        .encode(&mut domestic);
        assert!(decode_trade_update(key, &domestic).is_err());
    }
}
