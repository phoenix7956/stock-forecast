//! Web 服务共用的「持仓全量预测」聚合 + 缓存。
//! lib (CLI 复用) 与 bin server 都从这一份拿, 避免抄第二份。

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::RwLock;

use crate::cli::{holdings_map, load_holdings, load_index, load_stock, StockData};
use crate::model::{build_forecast, StockForecast};

#[derive(Default, Clone)]
pub struct ForecastCache {
    inner: Arc<RwLock<HashMap<String, StockForecast>>>,
}

impl ForecastCache {
    pub fn get(&self, key: &str) -> Option<StockForecast> {
        self.inner.blocking_read().get(key).cloned()
    }
    pub fn put(&self, key: String, f: StockForecast) {
        self.inner.blocking_write().insert(key, f);
    }
}

#[derive(serde::Serialize)]
pub struct ForecastMeta {
    pub holdings_csv: String,
    pub days: usize,
    pub mc: u64,
    pub seed: u64,
    pub n_holdings: usize,
    pub n_ok: usize,
    pub errors: Vec<String>,
}

pub fn forecast_all_holdings(
    holdings_csv: &std::path::Path,
    days: usize,
    mc: u64,
    seed: u64,
) -> anyhow::Result<(ForecastMeta, Vec<StockForecast>)> {
    let list = load_holdings(&std::path::PathBuf::from(holdings_csv.as_os_str()))?;
    let hmap = holdings_map(&list);
    let idx = load_index("sh000001", 320)?;

    let mut out: Vec<StockForecast> = Vec::with_capacity(list.len());
    let mut errors: Vec<String> = Vec::new();
    for h in &list {
        let sd: Result<StockData, _> = load_stock(&h.code, days, "auto", &hmap);
        let sd = match sd {
            Ok(sd) => sd,
            Err(e) => {
                errors.push(format!("{} {}: {}", h.code, h.name, e));
                continue;
            }
        };
        let f = build_forecast(
            &sd.code,
            &sd_name(&sd),
            &sd.bars,
            &idx,
            &sd.baseline.date,
            sd.baseline.close,
            &sd.future_days,
            mc,
            seed.wrapping_add(fnv(&sd.code)),
            // 本项目只看走势, 不带成本/数量 (holding 恒为 None)
            None,
            false,
        );
        out.push(f);
    }
    if out.is_empty() {
        anyhow::bail!("holdings.csv 没有可预测的持仓: {}", errors.join("; "));
    }
    Ok((
        ForecastMeta {
            holdings_csv: holdings_csv.to_string_lossy().to_string(),
            days,
            mc,
            seed,
            n_holdings: list.len(),
            n_ok: out.len(),
            errors,
        },
        out,
    ))
}

fn sd_name(sd: &StockData) -> String {
    sd.holding.as_ref().map(|h| h.name.clone()).unwrap_or_else(|| sd.code.clone())
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
