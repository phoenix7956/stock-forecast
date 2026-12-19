//! 报告输出层：Markdown 报告 + CSV 明细。
//!
//! 输出目录默认 <当前目录>/out（可通过 CLI `--outdir` 覆盖），
//! 文件名带基线日：forecast_<YYYYMMDD>.md / forecast_<YYYYMMDD>.csv。
//!
//! 铁律（对应上一轮验收 FAIL）：
//!   - 实测行只填 <= 基线日的日期；预测行只填基线日之后的未来交易日。
//!   - 同一张表内不允许出现同一日期（实测与预测日期集合互斥）。
//!   - 报告写明 ATR 为 Wilder ATR14，标注 ATR 占基准收盘百分比。

use anyhow::{Context, Result};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::model::StockForecast;

/// 报告上下文（全局口径信息）
pub struct ReportMeta {
    pub baseline_date: String,
    pub data_source: String,
    pub mc_paths: u64,
    pub days: usize,
    pub variant_main: char,
    pub index_code: String,
    pub beta_window: usize,
    pub kappa: f64,
    pub generated_at: String,
}

fn fmt_f(v: f64, d: usize) -> String {
    format!("{:.*}", d, v)
}

fn fmt_opt(v: Option<f64>, d: usize) -> String {
    match v {
        Some(x) => fmt_f(x, d),
        None => "-".to_string(),
    }
}

/// 汇总结构：一只股票 + 其持仓信息
pub struct ReportItem {
    pub forecast: StockForecast,
    /// (成本价, 数量)
    pub holding: Option<(f64, f64)>,
}

// ---------------------------------------------------------------------------
// CSV
// ---------------------------------------------------------------------------

/// CSV 明细：(股票代码, 日期, 类型[实测/预测], 开, 高, 低, 收, P25, P50, P75)
pub fn write_csv(dir: &Path, meta: &ReportMeta, items: &[ReportItem]) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("创建输出目录失败: {}", dir.display()))?;
    let stem = meta.baseline_date.replace('-', "");
    let path = dir.join(format!("forecast_{}.csv", stem));

    let mut wtr = csv::Writer::from_path(&path)
        .with_context(|| format!("打开 CSV 写入失败: {}", path.display()))?;
    wtr.write_record([
        "code", "date", "type", "open", "high", "low", "close", "p25", "p50", "p75",
    ])?;

    for it in items {
        let f = &it.forecast;
        // ---- 实测行：只允许 <= 基线日 ----
        for r in &f.measured {
            assert!(
                r.date <= meta.baseline_date,
                "CSV 实测行日期晚于基线日: {} > {}",
                r.date,
                meta.baseline_date
            );
            wtr.write_record([
                f.code.as_str(),
                r.date.as_str(),
                "实测",
                &fmt_f(r.open, 3),
                &fmt_f(r.high, 3),
                &fmt_f(r.low, 3),
                &fmt_f(r.close, 3),
                "",
                &fmt_f(r.close, 3),
                "",
            ])?;
        }
        // ---- 预测行：只允许 > 基线日 ----
        let main = f
            .variants
            .iter()
            .find(|v| v.key == meta.variant_main)
            .expect("缺少主变体");
        for r in &main.rows {
            assert!(
                r.date > meta.baseline_date,
                "CSV 预测行日期未晚于基线日: {} <= {}",
                r.date,
                meta.baseline_date
            );
            assert!(
                r.high_p50 >= r.low_p50,
                "CSV 预测行 high_p50 < low_p50: {} / {}",
                r.high_p50,
                r.low_p50
            );
            wtr.write_record([
                f.code.as_str(),
                r.date.as_str(),
                "预测",
                &fmt_f(r.close_p50, 3),
                &fmt_f(r.high_p50, 3),
                &fmt_f(r.low_p50, 3),
                &fmt_f(r.close_p50, 3),
                &fmt_f(r.close_p25, 3),
                &fmt_f(r.close_p50, 3),
                &fmt_f(r.close_p75, 3),
            ])?;
        }
    }
    wtr.flush().context("CSV flush 失败")?;
    Ok(path)
}

// ---------------------------------------------------------------------------
// Markdown
// ---------------------------------------------------------------------------

pub fn write_markdown(dir: &Path, meta: &ReportMeta, items: &[ReportItem]) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("创建输出目录失败: {}", dir.display()))?;
    let stem = meta.baseline_date.replace('-', "");
    let path = dir.join(format!("forecast_{}.md", stem));

    let mut md = String::new();

    // ① 基准与口径说明
    let _ = writeln!(md, "# 持仓预测报告 · 基线日 {}", meta.baseline_date);
    let _ = writeln!(md);
    let _ = writeln!(md, "## ① 基准与口径说明");
    let _ = writeln!(md);
    let _ = writeln!(md, "| 项 | 值 |");
    let _ = writeln!(md, "| --- | --- |");
    let _ = writeln!(md, "| 数据源 | {} |", meta.data_source);
    let _ = writeln!(md, "| 基线日 | {} |", meta.baseline_date);
    let _ = writeln!(md, "| 预测交易日数 | {} |", meta.days);
    let _ = writeln!(md, "| 蒙特卡洛路径数 N | {} |", meta.mc_paths);
    let _ = writeln!(md, "| 主表变体 | {} |", meta.variant_main);
    let _ = writeln!(md, "| β 回归窗口 | 最近 {} 个交易日 |", meta.beta_window);
    let _ = writeln!(md, "| β 基准指数 | {} |", meta.index_code);
    let _ = writeln!(md, "| OU 均值回复速度 κ | {} |", meta.kappa);
    let _ = writeln!(md, "| 生成时间 | {} |", meta.generated_at);
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "**ATR 口径**：Wilder ATR14 = RMA(TR, 14)，α = 1/14，种子 = 前 14 根 TR 的 SMA；\
         TR = max(high-low, |high-prev_close|, |low-prev_close|)。\
         ATR 只使用基线日及之前的 K 线计算，绝不混入未来预测数据。表中 `ATR%` = ATR14 ÷ 基线收盘 × 100%。"
    );
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "**实测/预测分离**：实测表只含 ≤ 基线日的日期，预测表只含基线日之后的未来 {} 个交易日，两表日期不重叠。",
        meta.days
    );
    let _ = writeln!(md);
    let _ = writeln!(md, "**三个变体**：");
    let _ = writeln!(
        md,
        "- A：μ20 漂移（OU 目标 = 最近 20 日收盘均值）+ β×指数收益 + 残差 —— 主表用此变体"
    );
    let _ = writeln!(md, "- B：零漂移（OU 目标 = 基线收盘 S）+ β×指数收益 + 残差");
    let _ = writeln!(
        md,
        "- C：零漂移（无 OU 项）+ 指数随机游走 + β×指数收益 + 残差"
    );
    let _ = writeln!(md);

    // ② 持仓汇总表
    let _ = writeln!(md, "## ② 持仓汇总");
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "| 代码 | 名称 | 数量 | 成本价 | 基线收盘 | 市值 | 浮动盈亏% |"
    );
    let _ = writeln!(md, "| --- | --- | ---: | ---: | ---: | ---: | ---: |");
    let mut total_mv = 0.0;
    let mut total_cost = 0.0;
    for it in items {
        let f = &it.forecast;
        match it.holding {
            Some((cost, qty)) => {
                let mv = f.baseline_close * qty;
                let cb = cost * qty;
                let pnl = if cb != 0.0 {
                    (mv / cb - 1.0) * 100.0
                } else {
                    0.0
                };
                total_mv += mv;
                total_cost += cb;
                let _ = writeln!(
                    md,
                    "| {} | {} | {} | {} | {} | {} | {:+.2}% |",
                    f.code,
                    f.name,
                    qty as i64,
                    fmt_f(cost, 3),
                    fmt_f(f.baseline_close, 3),
                    fmt_f(mv, 0),
                    pnl
                );
            }
            None => {
                let _ = writeln!(
                    md,
                    "| {} | {} | - | - | {} | - | - |",
                    f.code,
                    f.name,
                    fmt_f(f.baseline_close, 3)
                );
            }
        }
    }
    if total_cost != 0.0 {
        let _ = writeln!(
            md,
            "| **合计** |  |  |  |  | **{}** | **{:+.2}%** |",
            fmt_f(total_mv, 0),
            (total_mv / total_cost - 1.0) * 100.0
        );
    }
    let _ = writeln!(md);

    // ③ 每只股票一节
    for it in items {
        let f = &it.forecast;
        let main = f
            .variants
            .iter()
            .find(|v| v.key == meta.variant_main)
            .expect("缺少主变体");

        let _ = writeln!(md, "## ③.{} {}（{}）", f.code, f.name, f.code);
        let _ = writeln!(md);
        let _ = writeln!(
            md,
            "基线收盘 **{}** ｜ Wilder ATR14 = **{}**（{:.2}% 收盘） ｜ β = **{:.3}**（R² = {:.3}，窗口 {} 日） ｜ \
             σ 日 = {:.2}%（年化 {:.1}%） ｜ μ20 = {}",
            fmt_f(f.baseline_close, 3),
            fmt_f(f.atr14, 4),
            f.atr_pct * 100.0,
            f.beta,
            f.r2,
            f.beta_window,
            f.sigma_daily * 100.0,
            f.sigma_annual * 100.0,
            fmt_f(f.mu20, 3)
        );
        let _ = writeln!(md);

        // ---- 技术面判读（基线日状态）----
        write_trend_read(&mut md, f);
        let _ = writeln!(md);

        // 实测表
        let _ = writeln!(
            md,
            "**实测（最近 {} 个交易日，日期全部 ≤ 基线日）**",
            f.measured.len()
        );
        let _ = writeln!(md);
        let _ = writeln!(
            md,
            "| 日期 | 开 | 高 | 低 | 收 | MA5 | MA10 | MA20 | MA60 | DIF | DEA | MACD柱 | RSI14 | 近20日涨跌% |"
        );
        let _ = writeln!(
            md,
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        );
        for r in &f.measured {
            let _ = writeln!(
                md,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                r.date,
                fmt_f(r.open, 3),
                fmt_f(r.high, 3),
                fmt_f(r.low, 3),
                fmt_f(r.close, 3),
                fmt_opt(r.ma5, 3),
                fmt_opt(r.ma10, 3),
                fmt_opt(r.ma20, 3),
                fmt_opt(r.ma60, 3),
                fmt_opt(r.dif, 4),
                fmt_opt(r.dea, 4),
                fmt_opt(r.hist, 4),
                fmt_opt(r.rsi14, 2),
                fmt_opt(r.ret20.map(|v| v * 100.0), 2)
            );
        }
        let _ = writeln!(md);

        // 预测表
        let _ = writeln!(
            md,
            "**预测（未来 {} 个交易日，日期全部 > 基线日，变体 {}）**",
            main.rows.len(),
            meta.variant_main
        );
        let _ = writeln!(md);
        let _ = writeln!(
            md,
            "| 日期 | 收盘 P25 | 收盘 P50 | 收盘 P75 | 盘中最高 P50 | 盘中最低 P50 |"
        );
        let _ = writeln!(md, "| --- | ---: | ---: | ---: | ---: | ---: |");
        for r in &main.rows {
            let _ = writeln!(
                md,
                "| {} | {} | {} | {} | {} | {} |",
                r.date,
                fmt_f(r.close_p25, 3),
                fmt_f(r.close_p50, 3),
                fmt_f(r.close_p75, 3),
                fmt_f(r.high_p50, 3),
                fmt_f(r.low_p50, 3)
            );
        }
        let _ = writeln!(md);

        // ---- 路径概率表（分析层，路径计数法）----
        write_prob_table(&mut md, f, meta);
        let _ = writeln!(md);

        // 区间统计
        let _ = writeln!(md, "**区间统计（{} 日路径）**", main.rows.len());
        let _ = writeln!(md);
        let _ = writeln!(md, "| 指标 | 值 |");
        let _ = writeln!(md, "| --- | ---: |");
        let _ = writeln!(
            md,
            "| 区间最低价 均值 | {} |",
            fmt_f(main.period.low_mean, 3)
        );
        let _ = writeln!(md, "| 区间最低价 P25 | {} |", fmt_f(main.period.low_p25, 3));
        let _ = writeln!(
            md,
            "| 区间最高价 均值 | {} |",
            fmt_f(main.period.high_mean, 3)
        );
        let _ = writeln!(
            md,
            "| 区间最高价 P75 | {} |",
            fmt_f(main.period.high_p75, 3)
        );
        let _ = writeln!(md, "| 期末收盘 P25 | {} |", fmt_f(main.period.final_p25, 3));
        let _ = writeln!(md, "| 期末收盘 P50 | {} |", fmt_f(main.period.final_p50, 3));
        let _ = writeln!(md, "| 期末收盘 P75 | {} |", fmt_f(main.period.final_p75, 3));
        let _ = writeln!(md);

        // 关键位
        let _ = writeln!(md, "**关键位（基于基线收盘 S 与 Wilder ATR14）**");
        let _ = writeln!(md);
        let _ = writeln!(md, "| 档位 | 价格 | 相对基线收盘 |");
        let _ = writeln!(md, "| --- | ---: | ---: |");
        for (label, px) in &f.key_levels {
            let pct = if f.baseline_close != 0.0 {
                (px / f.baseline_close - 1.0) * 100.0
            } else {
                0.0
            };
            let _ = writeln!(md, "| {} | {} | {:+.2}% |", label, fmt_f(*px, 3), pct);
        }
        let _ = writeln!(md);

        // ---- 预测解读（结论层）----
        write_reading(&mut md, f, meta);
    }

    // ④ 三变体对比表
    let _ = writeln!(md, "## ④ 三变体对比（期末收盘 P50 与区间高低）");
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "| 代码 | 名称 | 变体 | 期末收盘 P25 | 期末收盘 P50 | 期末收盘 P75 | 区间最低均值 | 区间最低 P25 | 区间最高均值 | 区间最高 P75 |"
    );
    let _ = writeln!(
        md,
        "| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );
    for it in items {
        let f = &it.forecast;
        for v in &f.variants {
            let _ = writeln!(
                md,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                f.code,
                f.name,
                v.key,
                fmt_f(v.period.final_p25, 3),
                fmt_f(v.period.final_p50, 3),
                fmt_f(v.period.final_p75, 3),
                fmt_f(v.period.low_mean, 3),
                fmt_f(v.period.low_p25, 3),
                fmt_f(v.period.high_mean, 3),
                fmt_f(v.period.high_p75, 3)
            );
        }
    }
    let _ = writeln!(md);
    let _ = writeln!(md, "**逐日期末收盘 P50 三变体对比**");
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "| 代码 | 交易日 | A 收盘 P50 | B 收盘 P50 | C 收盘 P50 |"
    );
    let _ = writeln!(md, "| --- | --- | ---: | ---: | ---: |");
    for it in items {
        let f = &it.forecast;
        let n = f.variants[0].rows.len();
        for t in 0..n {
            let _ = writeln!(
                md,
                "| {} | {} | {} | {} | {} |",
                f.code,
                f.variants[0].rows[t].date,
                fmt_f(f.variants[0].rows[t].close_p50, 3),
                fmt_f(f.variants[1].rows[t].close_p50, 3),
                fmt_f(f.variants[2].rows[t].close_p50, 3)
            );
        }
    }
    let _ = writeln!(md);

    // ---- 变体概率对比（主表变体 A）----
    let _ = writeln!(md, "### 三变体概率对比（主表变体 A 口径）");
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "| 代码 | 名称 | 变体 | 期末收盘>基线概率 | 触及S+1ATR | 触及S+2ATR | 跌破S-1ATR | 跌破S-2ATR | 期末收益期望 | 最大回撤均值 |"
    );
    let _ = writeln!(
        md,
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );
    for it in items {
        let f = &it.forecast;
        for v in &f.variants {
            let _ = writeln!(
                md,
                "| {} | {} | {} | {:.1}% | {:.1}% | {:.1}% | {:.1}% | {:.1}% | {:+.2}% | {:+.2}% |",
                f.code,
                f.name,
                v.key,
                v.prob.p_close_up * 100.0,
                v.prob.p_touch_up1 * 100.0,
                v.prob.p_touch_up2 * 100.0,
                v.prob.p_touch_dn1 * 100.0,
                v.prob.p_touch_dn2 * 100.0,
                v.prob.exp_return_pct,
                v.prob.dd_mean_pct
            );
        }
    }
    let _ = writeln!(md);

    // ---- 组合层结论 ----
    write_portfolio_conclusion(&mut md, items);

    // ⑤ 模型局限
    let _ = writeln!(md, "## ⑤ 模型局限说明");
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "1. **蒙特卡洛不预测跳空**：模型以基线收盘为起点逐日推进，开盘价取上一日收盘，不含隔夜跳空；\
         现实中的高开/低开不会出现在结果里。"
    );
    let _ = writeln!(
        md,
        "2. **不预测停牌与交易异常**：若个股停牌或临时停牌，模型仍按连续交易日推进，会低估路径断裂风险。"
    );
    let _ = writeln!(
        md,
        "3. **不预测公告与事件冲击**：业绩预告、重组、监管问询、政策等事件驱动的跳跃式波动不在模型内。"
    );
    let _ = writeln!(
        md,
        "4. **收益分布假设**：个股残差与指数收益均假设正态、参数固定（β、σ 走历史窗口），\
         波动率聚集与厚尾未被捕捉，尾部风险被低估。"
    );
    let _ = writeln!(
        md,
        "5. **OU 目标是历史统计量**：μ20 / 基线收盘来自已实现历史，对趋势性行情会系统性低估延续、\
         高估均值回复；三个变体的差异正是对该假设的敏感性。"
    );
    let _ = writeln!(
        md,
        "6. **日历假设**：12 月末至元旦无长假，未来 {} 个交易日为连续交易日；节假日前后的成交与情绪季节性未建模。",
        meta.days
    );
    let _ = writeln!(
        md,
        "7. **回测缺失**：本报告只做前瞻性模拟，未做样本外回测校准，分位数不等同于真实概率。"
    );
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "> 本报告为量化模型输出，不构成投资建议。关键位（±ATR）是模型口径下的观察区间，不是买卖指令。"
    );

    std::fs::write(&path, md).with_context(|| format!("写入 Markdown 失败: {}", path.display()))?;
    Ok(path)
}

// ---------------------------------------------------------------------------
// 分析层：技术面判读 / 路径概率表 / 预测解读 / 组合结论
// ---------------------------------------------------------------------------

use crate::model::{ProbStats, TrendState};

fn pct(v: f64) -> String {
    format!("{:.1}%", v * 100.0)
}

/// 基线日技术面判读
fn write_trend_read(md: &mut String, f: &crate::model::StockForecast) {
    let t: &TrendState = &f.trend;
    let _ = writeln!(md, "**基线日技术面判读（{}）**", f.baseline_date);
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "- 均线结构：{}；MA5={}，MA20={}，MA60={}",
        t.trend_text,
        fmt_opt(t.ma5, 3),
        fmt_opt(t.ma20, 3),
        fmt_opt(t.ma60, 3)
    );
    let _ = writeln!(
        md,
        "- 动能：{}，{}；DIF={}，DEA={}，MACD柱={}",
        t.macd_state,
        t.macd_hist_state,
        fmt_opt(t.dif, 4),
        fmt_opt(t.dea, 4),
        fmt_opt(t.hist, 4)
    );
    let _ = writeln!(
        md,
        "- 摆动：{}；RSI14={}（{}）；近20日涨跌={}",
        t.vol_text,
        fmt_opt(t.rsi14, 2),
        t.rsi_zone,
        match t.ret20 {
            Some(v) => format!("{:+.2}%", v * 100.0),
            None => "-".to_string(),
        }
    );
    if let (Some(r20), Some(r60)) = (t.above_ma20, t.above_ma60) {
        let _ = writeln!(
            md,
            "- 位置判定：{}",
            match (r20, r60) {
                (true, true) => "多头位置（价在 MA20、MA60 之上）",
                (false, false) => "空头位置（价在 MA20、MA60 之下）",
                (true, false) => "反弹未确认（站上 MA20 但仍在 MA60 之下）",
                _ => "中期压制（跌破 MA20 但仍在 MA60 之上）",
            }
        );
    }
    let _ = writeln!(md);
}

/// 路径概率表（分析核心）
fn write_prob_table(md: &mut String, f: &crate::model::StockForecast, meta: &ReportMeta) {
    let p: &ProbStats = &f.prob;
    let _ = writeln!(
        md,
        "**路径概率（{} 条蒙特卡洛路径逐条计数，非正态近似）**",
        meta.mc_paths
    );
    let _ = writeln!(md);
    let _ = writeln!(md, "| 指标 | 概率 | 含义 |");
    let _ = writeln!(md, "| --- | ---: | --- |");
    let _ = writeln!(
        md,
        "| 期末收盘 > 基线收盘 {} | {} | 10 日后收在基线之上的概率 |",
        fmt_f(f.baseline_close, 3),
        pct(p.p_close_up)
    );
    let _ = writeln!(
        md,
        "| 期末收盘 < 基线收盘 {} | {} | 10 日后收在基线之下的概率 |",
        fmt_f(f.baseline_close, 3),
        pct(p.p_close_down)
    );
    let _ = writeln!(
        md,
        "| 10 日内最高曾触及 S+1×ATR | {} | 上方第一压力被测试的概率 |",
        pct(p.p_touch_up1)
    );
    let _ = writeln!(
        md,
        "| 10 日内最高曾触及 S+2×ATR | {} | 上方第二压力被测试的概率 |",
        pct(p.p_touch_up2)
    );
    let _ = writeln!(
        md,
        "| 10 日内最低曾跌破 S-1×ATR | {} | 下方第一支撑被测试的概率 |",
        pct(p.p_touch_dn1)
    );
    let _ = writeln!(
        md,
        "| 10 日内最低曾跌破 S-2×ATR | {} | 下方第二支撑被测试的概率 |",
        pct(p.p_touch_dn2)
    );
    let _ = writeln!(
        md,
        "| 期末收盘 > S+1×ATR | {} | 10 日后强势收在第一压力之上的概率 |",
        pct(p.p_final_up1)
    );
    let _ = writeln!(
        md,
        "| 期末收盘 < S-1×ATR | {} | 10 日后弱势收在第一支撑之下的概率 |",
        pct(p.p_final_dn1)
    );
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "- 期末收盘期望 **{}**（相对基线 **{:+.2}%**）",
        fmt_f(p.exp_final, 3),
        p.exp_return_pct
    );
    let _ = writeln!(
        md,
        "- 10 日内最大回撤：均值 **{:+.2}%**，P25 **{:+.2}%**（P25 = 较差 25% 情形的回撤水平）",
        p.dd_mean_pct, p.dd_p25_pct
    );
    let _ = writeln!(md);
}

/// 单只股票的预测解读（结论层）
fn write_reading(md: &mut String, f: &crate::model::StockForecast, _meta: &ReportMeta) {
    let p = &f.prob;
    let t = &f.trend;
    let _ = writeln!(md, "**预测解读**");
    let _ = writeln!(md);

    // 方向
    let bias = if p.p_close_up >= 0.6 {
        "偏多"
    } else if p.p_close_up <= 0.4 {
        "偏空"
    } else {
        "中性震荡"
    };
    let _ = writeln!(
        md,
        "- **方向**：{bias}。期末收盘高于基线的概率 **{}**，低于基线 **{}**。",
        pct(p.p_close_up),
        pct(p.p_close_down)
    );

    // 与技术面交叉验证（技术面方向 vs 模型方向，冲突要如实指出）
    let tech_bias = match (t.above_ma20, t.above_ma60) {
        (Some(true), Some(true)) => "偏多",
        (Some(false), Some(false)) => "偏空",
        (Some(true), Some(false)) => "中性偏多（反弹未确认）",
        _ => "中性偏空（中期压制）",
    };
    let (agree, agree_text) = if (tech_bias == "偏多" && bias == "偏多")
        || (tech_bias == "偏空" && bias == "偏空")
    {
        (true, "技术面与模型方向一致")
    } else if tech_bias.starts_with("中性") || bias == "中性震荡" {
        (true, "技术面与模型方向不冲突（一方未定方向）")
    } else {
        (false, "技术面与模型方向冲突")
    };
    let _ = writeln!(md, "- **交叉验证**：{tech_bias}（技术面）vs {bias}（模型）—— {agree_text}。基线日 MACD 为 {}，RSI 为 {}。",
        t.macd_state, t.rsi_zone);
    if !agree {
        let _ = writeln!(md, "  - ⚠️ **分歧说明**：均线结构偏多而模型概率偏空，意味着当前上行更可能是「均值回复目标已被拉过头的反弹」，而非趋势延续——按模型应降低仓位而不是加仓。");
    }

    // 区间含义
    let _ = writeln!(md, "- **区间含义**：10 日路径高点均值 {}、低点均值 {}；下沿被跌破（<S-1×ATR）的概率 {}，上沿被触及（>S+1×ATR）的概率 {}。",
        fmt_f(f.variants[0].period.high_mean, 3),
        fmt_f(f.variants[0].period.low_mean, 3),
        pct(p.p_touch_dn1), pct(p.p_touch_up1));
    let _ = writeln!(md, "- **风险刻度**：期望回撤 {:+.2}%，较差 25% 情形的回撤 {:+.2}%。以 {} 元的持仓成本计，10 日内触达成本价的概率需看下方支撑是否有效。",
        p.dd_mean_pct, p.dd_p25_pct,
        match f.holding { Some((c, _)) => fmt_f(c, 3), None => "-".to_string() });
    let _ = writeln!(md);

    // 观察/行动条件
    let up = f
        .key_levels
        .iter()
        .find(|(l, _)| l.starts_with("S+1"))
        .map(|(_, v)| *v)
        .unwrap_or(f.baseline_close);
    let dn = f
        .key_levels
        .iter()
        .find(|(l, _)| l.starts_with("S-1"))
        .map(|(_, v)| *v)
        .unwrap_or(f.baseline_close);
    let _ = writeln!(md, "- **观察条件**：站上 {} 并放量 = 上方压力被吸收（触及概率 {}）；跌破 {} = 下方支撑失守（跌破概率 {}）。",
        fmt_f(up, 3), pct(p.p_touch_up1), fmt_f(dn, 3), pct(p.p_touch_dn1));

    // 预测兑现度对照（基线日之后的真实走势）
    if f.latest_date > f.baseline_date {
        let chg = (f.latest_close / f.baseline_close - 1.0) * 100.0;
        let d1 = f.variants[0]
            .rows
            .first()
            .map(|r| r.close_p50)
            .unwrap_or(f.baseline_close);
        let _ = writeln!(md, "- **兑现度对照**：{} 实际收盘 {}（{:+.2}%），变体 A 首日 P50 为 {}，模型与实际的偏离 **{:+.2}%**。",
            f.latest_date, fmt_f(f.latest_close, 3), chg, fmt_f(d1, 3),
            (f.latest_close / d1 - 1.0) * 100.0);
    }
    let _ = writeln!(md);
}

/// 组合层结论
fn write_portfolio_conclusion(md: &mut String, items: &[ReportItem]) {
    let _ = writeln!(md, "## ④-b 组合层结论");
    let _ = writeln!(md);

    // 按期末收盘期望收益排序
    let mut ranked: Vec<&ReportItem> = items.iter().collect();
    ranked.sort_by(|a, b| {
        b.forecast
            .prob
            .exp_return_pct
            .partial_cmp(&a.forecast.prob.exp_return_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let _ = writeln!(md, "**按模型期末收益期望排序（变体 A）**");
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "| 排名 | 代码 | 名称 | 期末收益期望 | 收在基线之上概率 | 期望回撤 | 判定 |"
    );
    let _ = writeln!(md, "| ---: | --- | --- | ---: | ---: | ---: | --- |");
    for (i, it) in ranked.iter().enumerate() {
        let f = &it.forecast;
        let judge = if f.prob.p_close_up >= 0.55 {
            "偏多（模型概率支持）"
        } else if f.prob.p_close_up <= 0.45 {
            "偏空（模型概率不支持）"
        } else {
            "中性（方向未定）"
        };
        let _ = writeln!(
            md,
            "| {} | {} | {} | {:+.2}% | {} | {:+.2}% | {} |",
            i + 1,
            f.code,
            f.name,
            f.prob.exp_return_pct,
            pct(f.prob.p_close_up),
            f.prob.dd_mean_pct,
            judge
        );
    }
    let _ = writeln!(md);

    // 组合加权
    let mut mv_sum = 0.0;
    let mut w_ret = 0.0;
    let mut w_dd = 0.0;
    for it in items {
        let f = &it.forecast;
        let mv = f.baseline_close * f.holding.map(|(_, q)| q).unwrap_or(0.0);
        mv_sum += mv;
        w_ret += mv * f.prob.exp_return_pct;
        w_dd += mv * f.prob.dd_mean_pct;
    }
    if mv_sum > 0.0 {
        let _ = writeln!(md, "**组合加权（按基线市值）**");
        let _ = writeln!(md);
        let _ = writeln!(md, "- 组合市值 **{}** 元", fmt_f(mv_sum, 0));
        let _ = writeln!(md, "- 加权期末收益期望 **{:+.2}%**", w_ret / mv_sum);
        let _ = writeln!(md, "- 加权期望回撤 **{:+.2}%**", w_dd / mv_sum);
        let _ = writeln!(md);
    }
}
