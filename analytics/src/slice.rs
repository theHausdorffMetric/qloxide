//! Per-expiry smile slice: the discrete quotes an RND extraction consumes.

use qloxide::dates::Date;
use qloxide::instruments::PutOrCall;
use qloxide::market_data::quotes::{Disposition, QuoteDay, QuoteHistory};
use qloxide::market_data::{MarketData, MarketHistory, VolSurface};
use qloxide::pricing::black76::{Black76Params, black76_price};

use crate::{Error, Result};

/// A single-expiry smile as discrete forward-space call quotes.
///
/// Strikes are the vol-grid *nodes* — the listed strikes the surface was
/// calibrated to. The grid interpolates linearly in vol between nodes, so
/// sampling anywhere else would inject artificial kinks exactly where the
/// density takes its second derivative; only the nodes carry information.
///
/// `calls` are undiscounted (forward) Black76 prices at the node vols:
/// with C̃ = e^{rT}·C the Breeden-Litzenberger identity is simply
/// q(K) = ∂²C̃/∂K², no discounting anywhere downstream.
#[derive(Clone, Debug)]
pub struct SmileSlice {
    pub underlying: String,
    pub valuation_date: String,
    /// Futures/forward price.
    pub f: f64,
    /// Time to expiry in years.
    pub t: f64,
    /// Strikes at the grid nodes, strictly increasing.
    pub strikes: Vec<f64>,
    /// Node lognormal vols.
    pub vols: Vec<f64>,
    /// Forward (undiscounted) call prices at the nodes.
    pub calls: Vec<f64>,
}

impl SmileSlice {
    /// Extract the slice for `id` from loaded market data.
    ///
    /// Requires a single-tenor `Grid` surface — the data qloxide-ice
    /// produces today. Multi-tenor extraction belongs to the calendar-
    /// constraint phase, not this PoC.
    pub fn from_market(market: &MarketData, id: &str) -> Result<SmileSlice> {
        let surface = market.vol_surface(id)?;
        let VolSurface::Grid {
            tenors,
            moneyness,
            vols,
        } = surface
        else {
            return Err(Error::Market(format!(
                "'{id}': need a Grid surface, found a non-Grid variant"
            )));
        };
        if tenors.len() != 1 {
            return Err(Error::Market(format!(
                "'{id}': expected a single tenor, found {} (multi-tenor needs calendar constraints)",
                tenors.len()
            )));
        }
        let t = tenors[0];
        let f = market.market_price(id)?;

        let mut strikes = Vec::with_capacity(moneyness.len());
        let mut node_vols = Vec::with_capacity(moneyness.len());
        let mut calls = Vec::with_capacity(moneyness.len());
        for (m, sigma) in moneyness.iter().zip(&vols[0]) {
            let k = f * m.exp();
            // r = 0 makes black76_price return the undiscounted (forward)
            // premium: e^{-rT}[F·N(d1) - K·N(d2)] with the discount = 1.
            let c = black76_price(
                Black76Params {
                    f,
                    k,
                    t,
                    r: 0.0,
                    sigma: *sigma,
                },
                PutOrCall::Call,
            )?;
            strikes.push(k);
            node_vols.push(*sigma);
            calls.push(c);
        }

        Ok(SmileSlice {
            underlying: id.to_string(),
            valuation_date: market.valuation_date().to_string(),
            f,
            t,
            strikes,
            vols: node_vols,
            calls,
        })
    }

    /// Extract the slice for `underlying` from a tier-1 quote-sidecar
    /// day — prices straight from the kept venue rows, no surface (and
    /// no implied-vol solve) anywhere in the path.
    ///
    /// Premiums undiscount to forward space through the conventions
    /// block (`C̃ = e^{rt}·premium`) and put legs parity-flip to calls
    /// (`C̃ = P̃ + F − K`, exact and model-free in forward space). The
    /// `vols` field carries the venue's *published* vols — diagnostics
    /// only, interpretable under the venue's own clock rather than the
    /// conventions `t`.
    ///
    /// Note the regime difference from [`SmileSlice::from_market`]:
    /// sidecar premiums are the raw rounded settles, so tick-level
    /// no-arbitrage violations reappear here by design (that is the
    /// honest tier-1 data the prefilter and the repair literature are
    /// about); Grid nodes under the ice-vol policy are the cleaned
    /// risk surface.
    pub fn from_quotes(day: &QuoteDay, underlying: &str) -> Result<SmileSlice> {
        let chain = day.chains.get(underlying).ok_or_else(|| {
            Error::Market(format!(
                "'{underlying}': no quote chain in the sidecar day {}",
                day.valuation_date
            ))
        })?;
        let (t, f, r) = (
            chain.conventions.t,
            chain.conventions.f,
            chain.conventions.r,
        );
        if t <= 0.0 {
            return Err(Error::Market(format!(
                "'{underlying}': expired chain (t = {t})"
            )));
        }
        let growth = (r * t).exp();

        let mut rows: Vec<(f64, f64, f64)> = Vec::new(); // (strike, vol, forward call)
        for q in &chain.quotes {
            if q.disposition != Disposition::Kept {
                continue;
            }
            let fwd_premium = q.premium * growth;
            let call = match q.side {
                PutOrCall::Call => fwd_premium,
                PutOrCall::Put => fwd_premium + f - q.strike,
            };
            rows.push((q.strike, q.published_vol, call));
        }
        rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

        Ok(SmileSlice {
            underlying: underlying.to_string(),
            valuation_date: day.valuation_date.to_string(),
            f,
            t,
            strikes: rows.iter().map(|r| r.0).collect(),
            vols: rows.iter().map(|r| r.1).collect(),
            calls: rows.iter().map(|r| r.2).collect(),
        })
    }

    /// Extract the slice for `underlying` from a tier-1 sidecar day using
    /// the venue's **published vols** instead of its rounded premiums:
    /// every kept strike is priced with Black76 at `published_vol` on the
    /// chain's own forward and clock, no implied-vol solve anywhere.
    ///
    /// ICE publishes the vol as a float with four decimals of a percent
    /// (e.g. 33.7535 %), shared by the call and the put of a strike, while
    /// the premiums are rounded to the tick. The tick rounding is what
    /// turns a Breeden–Litzenberger density into a comb (noise floor
    /// √6ε/ΔK² against a peak density of ~0.03 at ΔK = 0.25); the vol
    /// floats carry the venue's smooth smile. The regime difference to
    /// [`SmileSlice::from_quotes`] is the same one as to the Grid: this is
    /// the venue's curve, not the raw settles.
    ///
    /// Calls and puts of one strike share the vol, so a strike appears
    /// once. Rows are kept in the chain's own disposition (only `Kept`).
    pub fn from_published_vols(day: &QuoteDay, underlying: &str) -> Result<SmileSlice> {
        let chain = day.chains.get(underlying).ok_or_else(|| {
            Error::Market(format!(
                "'{underlying}': no quote chain in the sidecar day {}",
                day.valuation_date
            ))
        })?;
        let (t, f) = (chain.conventions.t, chain.conventions.f);
        if t <= 0.0 {
            return Err(Error::Market(format!(
                "'{underlying}': expired chain (t = {t})"
            )));
        }
        let mut rows: Vec<(f64, f64)> = Vec::new(); // (strike, vol)
        for q in &chain.quotes {
            if q.disposition != Disposition::Kept {
                continue;
            }
            if !(q.published_vol.is_finite() && q.published_vol > 0.0) {
                continue;
            }
            match rows.iter_mut().find(|(k, _)| *k == q.strike) {
                // Call and put share ICE's vol; if a sidecar ever carried
                // two values, keep the smaller absolute-delta leg's later.
                Some(_) => {}
                None => rows.push((q.strike, q.published_vol)),
            }
        }
        rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        if rows.is_empty() {
            return Err(Error::Market(format!(
                "'{underlying}': no kept quotes with a published vol on {}",
                day.valuation_date
            )));
        }
        let mut calls = Vec::with_capacity(rows.len());
        for (k, sigma) in &rows {
            calls.push(black76_price(
                Black76Params {
                    f,
                    k: *k,
                    t,
                    r: 0.0,
                    sigma: *sigma,
                },
                PutOrCall::Call,
            )?);
        }
        Ok(SmileSlice {
            underlying: underlying.to_string(),
            valuation_date: day.valuation_date.to_string(),
            f,
            t,
            strikes: rows.iter().map(|r| r.0).collect(),
            vols: rows.iter().map(|r| r.1).collect(),
            calls,
        })
    }

    /// Vol at the node nearest the money (log-moneyness 0).
    pub fn atm_vol(&self) -> f64 {
        let mut best = (f64::MAX, 0.0);
        for (k, v) in self.strikes.iter().zip(&self.vols) {
            let dist = (k / self.f).ln().abs();
            if dist < best.0 {
                best = (dist, *v);
            }
        }
        best.1
    }
}

/// IDs of the Grid vol surfaces in a day record, sorted.
pub fn grid_ids(md: &MarketData) -> Vec<String> {
    let mut ids: Vec<String> = md
        .vol_surface_ids()
        .into_iter()
        .filter(|id| matches!(md.vol_surface(id), Ok(VolSurface::Grid { .. })))
        .map(str::to_string)
        .collect();
    ids.sort();
    ids
}

/// Load a one-file market history (qloxide arch §9: `market.json` *is*
/// the history), merging the sibling risk-tier vols history
/// (`market.json` ↔ `vols.json`) day-wise when it exists — book day
/// records are vol-free; the Grids live in the vols file.
pub fn load_history(path: &std::path::Path) -> Result<MarketHistory> {
    let mut history: MarketHistory = serde_json::from_str(&std::fs::read_to_string(path)?)?;
    if let Some(vols_path) = sibling_vols_path(path)
        && vols_path.exists()
    {
        let vols: MarketHistory = serde_json::from_str(&std::fs::read_to_string(&vols_path)?)?;
        history.merge_days(vols)?;
    }
    history.validate()?;
    Ok(history)
}

/// Select one day record (default: the last).
pub fn day_record(history: &MarketHistory, day: Option<Date>) -> Result<&MarketData> {
    Ok(match day {
        Some(d) => history.day(d)?,
        None => history.last()?,
    })
}

/// IDs of the quote chains in a sidecar day, sorted.
pub fn chain_ids(day: &QuoteDay) -> Vec<String> {
    day.chains.keys().cloned().collect()
}

/// Load the tier-1 quote sidecar conventionally paired with a market
/// file (`market.json` ↔ `quotes.json`), when it exists.
pub fn load_quotes(market_path: &std::path::Path) -> Result<Option<QuoteHistory>> {
    let Some(path) = sibling_file(market_path, "quotes.json") else {
        return Ok(None);
    };
    if !path.exists() {
        return Ok(None);
    }
    let quotes: QuoteHistory = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
    quotes.validate()?;
    Ok(Some(quotes))
}

/// The risk-tier vols file conventionally paired with a market file.
fn sibling_vols_path(path: &std::path::Path) -> Option<std::path::PathBuf> {
    sibling_file(path, "vols.json")
}

/// A sibling data product of a `market.json` file.
fn sibling_file(path: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    let file = path.file_name()?.to_str()?;
    (file == "market.json").then(|| path.with_file_name(name))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use qloxide::market_data::quotes::{Quote, QuoteChain, QuoteConventions};

    use super::*;

    /// A flat-vol sidecar day: call and put per strike, ICE-style shared
    /// vol, premiums rounded to the tick like the venue does.
    fn flat_day(sigma: f64, tick: f64) -> QuoteDay {
        let (f, t) = (80.0, 0.5);
        let mut quotes = Vec::new();
        for i in 0..21 {
            let k = 60.0 + 2.0 * i as f64;
            for side in [PutOrCall::Call, PutOrCall::Put] {
                let exact = black76_price(
                    Black76Params {
                        f,
                        k,
                        t,
                        r: 0.0,
                        sigma,
                    },
                    side,
                )
                .unwrap();
                quotes.push(Quote {
                    strike: k,
                    side,
                    premium: (exact / tick).round() * tick,
                    published_vol: sigma,
                    delta: 0.5,
                    disposition: Disposition::Kept,
                });
            }
        }
        // One dropped row must not appear.
        quotes.push(Quote {
            strike: 100.0,
            side: PutOrCall::Call,
            premium: 0.01,
            published_vol: sigma,
            delta: 0.01,
            disposition: Disposition::Dropped {
                reason: "test".into(),
            },
        });
        let mut chains = BTreeMap::new();
        chains.insert(
            "X".to_string(),
            QuoteChain {
                conventions: QuoteConventions { t, f, r: 0.0 },
                quotes,
            },
        );
        QuoteDay {
            valuation_date: "2026-01-02".parse().unwrap(),
            chains,
        }
    }

    #[test]
    fn test_published_vols_price_exactly_and_dedupe_strikes() {
        let day = flat_day(0.30, 0.01);
        let s = SmileSlice::from_published_vols(&day, "X").unwrap();
        assert_eq!(
            s.strikes.len(),
            21,
            "one row per strike, dropped row excluded"
        );
        assert!(s.strikes.windows(2).all(|w| w[0] < w[1]));
        assert!(s.vols.iter().all(|&v| v == 0.30));
        // Calls are the analytic Black76 prices at the published vol —
        // no tick rounding anywhere.
        for (k, c) in s.strikes.iter().zip(&s.calls) {
            let exact = black76_price(
                Black76Params {
                    f: 80.0,
                    k: *k,
                    t: 0.5,
                    r: 0.0,
                    sigma: 0.30,
                },
                PutOrCall::Call,
            )
            .unwrap();
            assert!((c - exact).abs() < 1e-12, "{k}: {c} vs {exact}");
        }
        // The premium-based slice of the same day carries the rounding:
        // one row per leg (puts parity-flipped), each within half a tick
        // of the exact call, and not all exact.
        let q = SmileSlice::from_quotes(&day, "X").unwrap();
        assert_eq!(q.strikes.len(), 42);
        let mut max_dev: f64 = 0.0;
        for (k, c) in q.strikes.iter().zip(&q.calls) {
            let i = s.strikes.iter().position(|x| x == k).unwrap();
            max_dev = max_dev.max((c - s.calls[i]).abs());
        }
        assert!(max_dev > 1e-4 && max_dev <= 0.005 + 1e-9, "{max_dev}");
    }

    #[test]
    fn test_published_vols_rejects_unknown_chain_and_expired() {
        let day = flat_day(0.30, 0.01);
        assert!(SmileSlice::from_published_vols(&day, "Y").is_err());
        let mut expired = day.clone();
        expired.chains.get_mut("X").unwrap().conventions.t = 0.0;
        assert!(SmileSlice::from_published_vols(&expired, "X").is_err());
    }
}
