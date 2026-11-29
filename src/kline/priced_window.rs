//! Shared execution schedules contain at most five strictly positive prices.
//! A zero slot denotes a skipped minute. Only VWAP needs per-minute weights.
use anyhow::{Result, ensure};

use super::{ExecutionModel, Kline, MinutePrices};

pub(crate) struct PricedWindow {
    prices: [f64; 5],
    vwap_weights: [f64; 3],
    average: f64,
    model: ExecutionModel,
    pub(crate) skipped: u8,
    pub(crate) fallback: u8,
}

impl PricedWindow {
    pub(super) fn from_candles(
        model: ExecutionModel,
        candles: &[Option<Kline>],
    ) -> Result<Option<Self>> {
        let count = model.sample_count();
        debug_assert_eq!(count, candles.len());
        let mut window = Self {
            prices: [0.0; 5],
            vwap_weights: [0.0; 3],
            average: 0.0,
            model,
            skipped: 0,
            fallback: 0,
        };
        let mut closes = [0.0; 5];
        let mut quote_volume = 0.0;
        for (index, &bar) in candles.iter().enumerate() {
            let Some(bar) = bar else { return Ok(None) };
            closes[index] = bar.close;
            if model == ExecutionModel::InstantTaker {
                window.prices[index] = bar.open;
            } else if bar.base_volume == 0.0 && bar.quote_volume == 0.0 {
                window.skipped += 1;
            } else {
                let Some(price) = bar.vwap() else {
                    return Ok(None);
                };
                window.prices[index] = price;
                if model == ExecutionModel::Vwap3m {
                    window.vwap_weights[index] = bar.base_volume;
                    quote_volume += bar.quote_volume;
                }
            }
        }
        if usize::from(window.skipped) == count || model == ExecutionModel::Twap3m {
            for (price, close) in window.prices[..count].iter_mut().zip(closes) {
                if *price == 0.0 {
                    *price = close;
                }
            }
            window.fallback = window.skipped;
            window.skipped = 0;
        }
        if model == ExecutionModel::Vwap3m {
            let total_volume: f64 = window.vwap_weights.iter().sum();
            window.average = if total_volume > 0.0 {
                quote_volume / total_volume
            } else {
                closes[..count].iter().sum::<f64>() / count as f64
            };
            for weight in &mut window.vwap_weights {
                *weight = if total_volume > 0.0 {
                    *weight / total_volume
                } else {
                    1.0 / count as f64
                };
            }
        } else {
            window.average =
                window.prices[..count].iter().sum::<f64>() / window.priced_count() as f64;
        }
        ensure!(
            window.average.is_finite() && window.average > 0.0,
            "invalid theoretical window VWAP"
        );
        Ok(Some(window))
    }

    fn priced_count(&self) -> usize {
        self.model.sample_count() - usize::from(self.skipped)
    }

    pub(crate) fn price(&self, index: usize) -> Option<f64> {
        let price = self.prices[index];
        (price > 0.0).then_some(price)
    }

    pub(crate) fn average(&self) -> f64 {
        self.average
    }

    pub(crate) fn quantity(&self, delta: f64, index: usize) -> f64 {
        if self.prices[index] == 0.0 {
            return 0.0;
        }
        if self.model == ExecutionModel::Vwap3m {
            delta * self.vwap_weights[index]
        } else {
            delta / self.priced_count() as f64
        }
    }

    pub(crate) fn to_minute_prices(&self) -> MinutePrices {
        let count = self.model.sample_count();
        let quantity_weights = if self.model == ExecutionModel::Vwap3m {
            self.vwap_weights.to_vec()
        } else {
            (0..count).map(|i| self.quantity(1.0, i)).collect()
        };
        MinutePrices {
            prices: (0..count).map(|i| self.price(i)).collect(),
            quantity_weights,
            execution_model: self.model,
            average_price: Some(self.average()),
            zero_volume_skipped_sample_count: self.skipped.into(),
            zero_volume_fallback_sample_count: self.fallback.into(),
        }
    }
}
