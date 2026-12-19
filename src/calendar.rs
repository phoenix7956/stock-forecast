//! 交易日历：跳过周六周日 + 内置 2026/2027 中国大陆法定节假日表。
//!
//! 数据来源口径：
//!   - 周末：按自然周判断（周一=0，周六=5，周日=6）。
//!   - 节假日：内置表。表中 `HOLIDAYS` 为「一定休市」集合；
//!     带 `// best-effort` 注释的条目是按常规放假规律推算的，可能与当年国务院
//!     正式公布的调休安排有出入，仅作参考（不影响 2026-12 之后的短期窗口）。
//!   - 本表**不含**「调休上班的周六/周日」（调休上班日 A 股依然休市，
//!     实际调休只影响上班不改变股市休市，故此处无需处理）。

use anyhow::{Context, Result};
use chrono::{Datelike, Duration, NaiveDate};

/// 2026/2027 中国大陆 A 股休市日（不含周末）
const HOLIDAYS: &[&str] = &[
    // ---- 2026 ----
    "2026-01-01", // 元旦
    "2026-01-02", // 元旦
    "2026-01-03", // 元旦
    "2026-02-16", // 春节(除夕) best-effort
    "2026-02-17", // 春节初一 best-effort
    "2026-02-18", // 春节初二 best-effort
    "2026-02-19", // 春节初三 best-effort
    "2026-02-20", // 春节初四 best-effort
    "2026-04-06", // 清明 best-effort
    "2026-05-01", // 劳动节
    "2026-05-04", // 劳动节 best-effort
    "2026-05-05", // 劳动节 best-effort
    "2026-06-19", // 端午 best-effort
    "2026-09-25", // 中秋 best-effort
    "2026-10-01", // 国庆
    "2026-10-02",
    "2026-10-05",
    "2026-10-06",
    "2026-10-07",
    // ---- 2027 ----
    "2027-01-01", // 元旦
    "2027-02-06", // 春节初一 best-effort
    "2027-02-08", // 春节初三 best-effort
    "2027-02-09", // 春节初四 best-effort
    "2027-02-10", // 春节初五 best-effort
    "2027-02-11", // 春节初六 best-effort
    "2027-02-12", // 春节初七 best-effort
    "2027-04-05", // 清明 best-effort
    "2027-05-03", // 劳动节 best-effort
    "2027-05-04", // 劳动节 best-effort
    "2027-05-05", // 劳动节 best-effort
    "2027-06-09", // 端午 best-effort
    "2027-09-15", // 中秋 best-effort
    "2027-10-01", // 国庆
    "2027-10-04",
    "2027-10-05",
    "2027-10-06",
    "2027-10-07",
];

fn is_holiday(d: &NaiveDate) -> bool {
    let s = d.format("%Y-%m-%d").to_string();
    HOLIDAYS.iter().any(|h| *h == s)
}

/// 是否为交易日（周一~周五且非节假日）
pub fn is_trading_day(d: &NaiveDate) -> bool {
    let wd = d.weekday().num_days_from_monday();
    if wd >= 5 {
        return false;
    }
    !is_holiday(d)
}

/// 从 last_close_date（最后一根 K 的日期，YYYY-MM-DD）之后，输出未来 n 个交易日。
/// last_close_date 当天不计入（它是已收盘的基线日）。
pub fn next_trading_days(last_close_date: &str, n: usize) -> Result<Vec<String>> {
    let base = NaiveDate::parse_from_str(last_close_date, "%Y-%m-%d")
        .with_context(|| format!("last_close_date 非法: {}", last_close_date))?;
    let mut out = Vec::with_capacity(n);
    let mut cur = base;
    while out.len() < n {
        cur += Duration::days(1);
        if is_trading_day(&cur) {
            out.push(cur.format("%Y-%m-%d").to_string());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_weekend_and_holidays() {
        // 2026-12-03 是周四，之后 10 个交易日
        let d = next_trading_days("2026-12-02", 10).unwrap();
        assert_eq!(d[0], "2026-12-03");
        assert_eq!(d[1], "2026-12-04");
        assert_eq!(d[2], "2026-12-07"); // 跳过周末
        assert_eq!(d.len(), 10);
        // 国庆休市
        let g = next_trading_days("2026-09-30", 3).unwrap();
        assert_eq!(g[0], "2026-10-08");
    }
}
