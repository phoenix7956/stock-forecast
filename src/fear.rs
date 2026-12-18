//! 指数恐慌择时指标：RSI14 超卖区 + 距年线偏离 + 历史命中率。
//!
//! 用法定位：只适用于指数/ETF 级别择时（事件研究：指数 RSI≤30 后 20 日胜率 54%~91%，
//! 个股同信号 10 日胜率仅 22%），与个股预测分区展示、互不混淆。
//! 数据：腾讯日 K（与个股同源），每次请求拉 900 根现算，命中率随行情自动更新。

use anyhow::{Context, Result};
use serde::Serialize;

use crate::data::fetch_qfq_day;
use crate::model::{percentile, rsi_series};

/// 跟踪的指数池
const INDICES: [(&str, &str); 4] = [
    ("sh000300", "沪深300"),
    ("sh000001", "上证指数"),
    ("sz399006", "创业板指"),
    ("sh000688", "科创50"),
];
/// 拉取的日 K 根数（约 3.5 年，MA250 + 事件研究都够用）
const BARS: usize = 900;
/// 迷你走势图保留的最近交易日数
const SPARK: usize = 120;
/// 事件研究的信号阈值与 horizon
const THRESHOLDS: [f64; 2] = [25.0, 30.0];
const HORIZONS: [usize; 3] = [10, 20, 60];

#[derive(Serialize)]
struct FearStat {
    thr: u32,
    h: usize,
    n: usize,
    mean: f64,
    median: f64,
    win: f64,
}

#[derive(Serialize)]
struct BaseStat {
    h: usize,
    mean: f64,
    win: f64,
}

#[derive(Serialize)]
struct Spark {
    dates: Vec<String>,
    rsi: Vec<f64>,
}

#[derive(Serialize)]
struct FearIndex {
    code: String,
    name: String,
    date: String,
    close: f64,
    rsi14: f64,
    /// 距 250 日年线偏离 %
    dev_ma250_pct: f64,
    /// 极度恐慌(<=25) / 恐慌(<=30) / 贪婪(>=70) / 中性
    zone: String,
    spark: Spark,
    stats: Vec<FearStat>,
    base: Vec<BaseStat>,
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// 事件研究：rsi <= thr 的全部交易日，fwd 日前向收益的 n/均值/中位/胜率（收益为小数）
fn event_stat(closes: &[f64], rsi: &[Option<f64>], thr: f64, fwd: usize) -> FearStat {
    let mut rets: Vec<f64> = Vec::new();
    for t in 15..closes.len().saturating_sub(fwd) {
        if let Some(r) = rsi[t] {
            if r <= thr {
                rets.push(closes[t + fwd] / closes[t] - 1.0);
            }
        }
    }
    let n = rets.len();
    if n == 0 {
        return FearStat { thr: thr as u32, h: fwd, n: 0, mean: f64::NAN, median: f64::NAN, win: f64::NAN };
    }
    let mean = rets.iter().sum::<f64>() / n as f64;
    let win = rets.iter().filter(|r| **r > 0.0).count() as f64 / n as f64;
    rets.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = percentile(&rets, 0.5);
    FearStat { thr: thr as u32, h: fwd, n, mean: round2(mean * 100.0), median: round2(median * 100.0), win: round2(win * 100.0) }
}

fn base_stat(closes: &[f64], fwd: usize) -> BaseStat {
    let mut rets: Vec<f64> = Vec::new();
    for t in 15..closes.len().saturating_sub(fwd) {
        rets.push(closes[t + fwd] / closes[t] - 1.0);
    }
    let n = rets.len();
    BaseStat {
        h: fwd,
        mean: round2(rets.iter().sum::<f64>() / n as f64 * 100.0),
        win: round2(rets.iter().filter(|r| **r > 0.0).count() as f64 / n as f64 * 100.0),
    }
}

fn one_index(code: &str, name: &str) -> Result<FearIndex> {
    let bars = fetch_qfq_day(code, BARS).with_context(|| format!("{} 指数日K拉取失败", name))?;
    anyhow::ensure!(bars.len() > 260, "{} 日K不足（{} 根）", name, bars.len());
    let closes: Vec<f64> = bars.iter().map(|b| b.close).collect();
    let rsi = rsi_series(&closes, 14);
    let last = bars.len() - 1;
    let close = closes[last];
    let rsi14 = rsi[last].context("RSI14 不可用")?;
    let ma250: f64 = closes[last - 249..=last].iter().sum::<f64>() / 250.0;
    let dev_ma250_pct = (close / ma250 - 1.0) * 100.0;
    let zone = if rsi14 <= 25.0 {
        "极度恐慌"
    } else if rsi14 <= 30.0 {
        "恐慌"
    } else if rsi14 >= 70.0 {
        "贪婪"
    } else {
        "中性"
    }
    .to_string();

    let start = bars.len().saturating_sub(SPARK);
    let spark = Spark {
        dates: bars[start..].iter().map(|b| b.date[5..].to_string()).collect(),
        rsi: rsi[start..]
            .iter()
            .map(|r| r.map(round2).unwrap_or(f64::NAN))
            .collect(),
    };

    let mut stats = Vec::new();
    for thr in THRESHOLDS {
        for h in HORIZONS {
            stats.push(event_stat(&closes, &rsi, thr, h));
        }
    }
    let base = HORIZONS.iter().map(|&h| base_stat(&closes, h)).collect();

    Ok(FearIndex {
        code: code.to_string(),
        name: name.to_string(),
        date: bars[last].date.clone(),
        close: round2(close),
        rsi14: round2(rsi14),
        dev_ma250_pct: round2(dev_ma250_pct),
        zone,
        spark,
        stats,
        base,
    })
}

/// 全部指数的恐慌指标（同步阻塞，调用方放 spawn_blocking）
pub fn compute_fear() -> Result<serde_json::Value> {
    let mut out = Vec::new();
    let mut errs = Vec::new();
    for (code, name) in INDICES {
        match one_index(code, name) {
            Ok(f) => out.push(f),
            Err(e) => errs.push(format!("{}: {:#}", name, e)),
        }
    }
    anyhow::ensure!(!out.is_empty(), "指数全部拉取失败: {}", errs.join("; "));
    let updated = out[0].date.clone();
    Ok(serde_json::json!({"updated": updated, "indices": out, "errors": errs}))
}
