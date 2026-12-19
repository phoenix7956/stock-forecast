//! 回测层：滚动起点（rolling-origin）验证预测精度。
//!
//! 做法：对每只股票，在最近 n 个基线日（间隔 step 个交易日）上，把日 K 截断到该日，
//! 走与生产完全相同的参数估计 + 蒙特卡洛路径，再和其后真实的 days 天收盘对照。
//!
//! 指标：
//!   MAE%    = |P50 − 实际收盘| / 实际收盘（分第 1/5/10 日 horizon）
//!   覆盖率  = 实际收盘落在 [P25, P75] 的比例（设计目标 ≈ 50%，过低=区间太窄，过高=太宽）
//!   朴素基准 = 直接用基线收盘价当预测（衡量模型相对"躺平"的增量）
//!   方向校准 = 预测上涨概率的均值 vs 实际上涨频率
//!
//! 用法：
//!   stock_forecast backtest [--codes 300278,...] [--days 10] [--mc 5000] [--n 24] [--step 5] [--legacy] [--seed 42]
//!   --legacy 用旧口径（正态+常数σ+固定κ+μ20+无涨跌停）跑同一批基线，做新旧对照。

use anyhow::{Context, Result};

use crate::cli::load_index;
use crate::data::fetch_qfq_day;
use crate::model::{build_sim_params, simulate_variant};

pub struct BtArgs {
    pub codes: Vec<String>,
    pub days: usize,
    pub mc: u64,
    pub n: usize,
    pub step: usize,
    pub legacy: bool,
    pub seed: u64,
    /// 覆盖 SimParams 的 drift_w / vol_mult（参数扫描用；None = 用模型默认）
    pub drift_w: Option<f64>,
    pub vol_mult: Option<f64>,
    /// β/σ/ν 估计窗口（None = 模型默认 BETA_WINDOW=120）
    pub window: Option<usize>,
    /// 波动率模型：garch（默认）或 ewma（对照）
    pub vol_model: crate::model::VolModel,
    /// 量比→σ 通道强度（None = 模型默认 VOLR_GAMMA）
    pub volr_gamma: Option<f64>,
    /// 上下行不对称（None = 模型默认 ASYM_ON）
    pub asym_on: Option<bool>,
    /// conformal 走前诊断：用更老基线校准逐股半宽倍数，看覆盖率的样本外改善
    pub conformal: bool,
}

#[derive(Default, Clone)]
struct Acc {
    // 按 horizon（0..days）累计
    mae: Vec<f64>,
    cov: Vec<f64>,
    naive: Vec<f64>,
    cnt: Vec<usize>,
    // 标量
    n_base: usize,
    p_up_sum: f64,
    up_real: usize,
}

impl Acc {
    fn new(days: usize) -> Self {
        Acc {
            mae: vec![0.0; days],
            cov: vec![0.0; days],
            naive: vec![0.0; days],
            cnt: vec![0; days],
            n_base: 0,
            p_up_sum: 0.0,
            up_real: 0,
        }
    }
    fn merge(&mut self, o: &Acc) {
        for i in 0..self.mae.len() {
            self.mae[i] += o.mae[i];
            self.cov[i] += o.cov[i];
            self.naive[i] += o.naive[i];
            self.cnt[i] += o.cnt[i];
        }
        self.n_base += o.n_base;
        self.p_up_sum += o.p_up_sum;
        self.up_real += o.up_real;
    }
    fn mae_at(&self, h: usize) -> f64 {
        if self.cnt[h] == 0 {
            f64::NAN
        } else {
            self.mae[h] / self.cnt[h] as f64 * 100.0
        }
    }
    fn cov_at(&self, h: usize) -> f64 {
        if self.cnt[h] == 0 {
            f64::NAN
        } else {
            self.cov[h] / self.cnt[h] as f64 * 100.0
        }
    }
    fn naive_at(&self, h: usize) -> f64 {
        if self.cnt[h] == 0 {
            f64::NAN
        } else {
            self.naive[h] / self.cnt[h] as f64 * 100.0
        }
    }
}

/// 最小可用基线下标：β 窗口 120 + OU 窗口 120 + ATR 预热 14，留足余量
const MIN_BASE_IDX: usize = 150;

pub fn run(a: &BtArgs) -> Result<()> {
    let index_full = load_index("sh000001", 320).context("回测拉取上证指数失败")?;

    println!(
        "\n[backtest] {}口径 · vol={:?} · {} 只 · 每只最多 {} 个基线 (间隔 {}) · 每条基线 {} 路径 · days={} · seed={}",
        if a.legacy { "旧(legacy)" } else { "新(v2)" },
        a.vol_model,
        a.codes.len(), a.n, a.step, a.mc, a.days, a.seed
    );
    println!(
        "{:<8} {:<6} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>9}",
        "代码",
        "基线数",
        "MAE@1",
        "MAE@5",
        "MAE@10",
        "覆盖@5",
        "覆盖@10",
        "朴素@10",
        "提升@10",
        "方向(预/实)"
    );

    let mut all = Acc::new(a.days);
    let mut n_stock_ok = 0;

    for code in &a.codes {
        let bars = match fetch_qfq_day(code, 320) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("[backtest] {} 取数失败: {:#}", code, e);
                continue;
            }
        };
        let mut acc = Acc::new(a.days);
        // conformal 诊断用：每条基线的 (P25, P50, P75, 实际@末日)。k 升序 = 时间从近到远
        let mut conf_rows: Vec<(f64, f64, f64, f64)> = Vec::new();

        for k in 0..a.n {
            let fwd_end = bars.len() as isize - 1 - (k * a.step) as isize;
            let base_i = fwd_end - a.days as isize;
            if base_i < MIN_BASE_IDX as isize {
                break;
            }
            let base_i = base_i as usize;
            let fwd_end = fwd_end as usize;

            let base_bars = &bars[..=base_i];
            let actual = &bars[base_i + 1..=fwd_end];
            if actual.len() < a.days {
                continue;
            }
            let bdate = base_bars.last().unwrap().date.clone();
            let s0 = base_bars.last().unwrap().close;
            // 指数截断到基线日（防前视）
            let idx_trunc: Vec<crate::data::Bar> = index_full
                .iter()
                .filter(|b| b.date.as_str() <= bdate.as_str())
                .cloned()
                .collect();
            if idx_trunc.len() < 130 {
                continue;
            }
            let dates: Vec<String> = actual.iter().map(|b| b.date.clone()).collect();

            let win = a.window.unwrap_or(crate::model::BETA_WINDOW);
            if base_i < win + 30 {
                break; // 窗口所需样本 + ATR/OU 预热不够
            }
            let cfg = crate::model::ModelCfg {
                vol_model: a.vol_model,
                volr_gamma: a.volr_gamma.unwrap_or(crate::model::VOLR_GAMMA),
                asym_on: a.asym_on.unwrap_or(crate::model::ASYM_ON),
            };
            let (_stats, mut sim, _atr) =
                build_sim_params(code, base_bars, &idx_trunc, s0, a.legacy, win, &cfg);
            if let Some(w) = a.drift_w {
                sim.drift_w = w;
            }
            if let Some(m) = a.vol_mult {
                sim.vol_mult = m;
            }
            let res = simulate_variant(
                'A',
                a.mc,
                a.days,
                &dates,
                &sim,
                a.seed.wrapping_add(k as u64 * 131),
            );

            acc.n_base += 1;
            acc.p_up_sum += res.prob.p_close_up;
            let final_actual = actual[a.days - 1].close;
            if final_actual > s0 {
                acc.up_real += 1;
            }
            if a.conformal {
                let row = &res.rows[a.days - 1];
                conf_rows.push((row.close_p25, row.close_p50, row.close_p75, final_actual));
            }
            for (t, a_bar) in actual.iter().enumerate().take(a.days) {
                let act = a_bar.close;
                if act <= 0.0 {
                    continue;
                }
                let row = &res.rows[t];
                acc.mae[t] += (row.close_p50 - act).abs() / act;
                acc.naive[t] += (s0 - act).abs() / act;
                if act >= row.close_p25 && act <= row.close_p75 {
                    acc.cov[t] += 1.0;
                }
                acc.cnt[t] += 1;
            }
        }

        if acc.n_base == 0 {
            println!("{:<8} 无可用基线", code);
            continue;
        }
        n_stock_ok += 1;
        let h1 = 0;
        let h5 = (4).min(a.days - 1);
        let h10 = a.days - 1;
        let impr = if acc.naive_at(h10) > 0.0 {
            (1.0 - acc.mae_at(h10) / acc.naive_at(h10)) * 100.0
        } else {
            f64::NAN
        };
        println!(
            "{:<8} {:<6} {:>6.2}% {:>6.2}% {:>6.2}% {:>6.1}% {:>6.1}% {:>6.2}% {:>+7.1}% {:>4.0}%/{:<4.0}%",
            code,
            acc.n_base,
            acc.mae_at(h1),
            acc.mae_at(h5),
            acc.mae_at(h10),
            acc.cov_at(h5),
            acc.cov_at(h10),
            acc.naive_at(h10),
            impr,
            acc.p_up_sum / acc.n_base as f64 * 100.0,
            acc.up_real as f64 / acc.n_base as f64 * 100.0,
        );
        // conformal 走前诊断：基线 j 用「更老」基线 (j+1..) 估半宽倍数 m（分位 50%，
        // 向 1 收缩、伪样本 20、夹 [0.7,1.5]），比较校准前后覆盖率——纯样本外。
        if a.conformal && conf_rows.len() >= 12 {
            let mut n_cal = 0usize;
            let mut hit_raw = 0usize;
            let mut hit_cal = 0usize;
            for j in 0..conf_rows.len() {
                let older = &conf_rows[j + 1..];
                if older.len() < 8 {
                    continue;
                }
                let (p25, p50, p75, act) = conf_rows[j];
                let hw = (p75 - p25) / 2.0;
                if hw <= 0.0 {
                    continue;
                }
                let mut zs: Vec<f64> = Vec::with_capacity(older.len());
                for &(a25, a50, a75, aact) in older.iter() {
                    let hw2 = ((a75 - a25) / 2.0).max(1e-12);
                    zs.push((aact - a50).abs() / hw2);
                }
                zs.sort_by(|x, y| x.partial_cmp(y).unwrap());
                let m_raw = crate::model::percentile(&zs, 0.5);
                let n_o = older.len() as f64;
                let m = ((n_o * m_raw + 20.0) / (n_o + 20.0)).clamp(0.7, 1.5);
                n_cal += 1;
                if act >= p25 && act <= p75 {
                    hit_raw += 1;
                }
                if (act - p50).abs() <= m * hw {
                    hit_cal += 1;
                }
            }
            if n_cal > 0 {
                println!(
                    "{:<8} conformal@10: 覆盖 {:.1}% → {:.1}% (可校准基线 {})",
                    code,
                    hit_raw as f64 / n_cal as f64 * 100.0,
                    hit_cal as f64 / n_cal as f64 * 100.0,
                    n_cal
                );
            }
        }
        all.merge(&acc);
    }

    if n_stock_ok > 0 {
        let h1 = 0;
        let h5 = (4).min(a.days - 1);
        let h10 = a.days - 1;
        let impr = if all.naive_at(h10) > 0.0 {
            (1.0 - all.mae_at(h10) / all.naive_at(h10)) * 100.0
        } else {
            f64::NAN
        };
        println!("{}", "-".repeat(96));
        println!(
            "{:<8} {:<6} {:>6.2}% {:>6.2}% {:>6.2}% {:>6.1}% {:>6.1}% {:>6.2}% {:>+7.1}% {:>4.0}%/{:<4.0}%",
            "整体",
            all.n_base,
            all.mae_at(h1),
            all.mae_at(h5),
            all.mae_at(h10),
            all.cov_at(h5),
            all.cov_at(h10),
            all.naive_at(h10),
            impr,
            all.p_up_sum / all.n_base as f64 * 100.0,
            all.up_real as f64 / all.n_base as f64 * 100.0,
        );
        println!(
            "\n读法: MAE 越低越好; 覆盖率设计目标≈50% (低了=区间偏窄, 高了=偏宽); 提升@10 = 相对朴素基准(躺平不动)的 MAE 改善; 方向 = 预测上涨概率均值 / 实际上涨频率"
        );
    }
    Ok(())
}

/// 解析 backtest 子命令参数（独立于主 CLI 解析器，避免动旧参数行为）。
pub fn parse(argv: &[String]) -> Result<BtArgs> {
    let mut a = BtArgs {
        codes: Vec::new(),
        days: 10,
        mc: 5000,
        n: 24,
        step: 5,
        legacy: false,
        seed: 42,
        drift_w: None,
        vol_mult: None,
        window: None,
        vol_model: crate::model::VOL_MODEL,
        volr_gamma: None,
        asym_on: None,
        conformal: false,
    };
    let mut i = 0;
    while i < argv.len() {
        let k = argv[i].as_str();
        let need = |i: &mut usize| -> Result<String> {
            *i += 1;
            argv.get(*i)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("参数 {} 缺少取值", k))
        };
        match k {
            "--codes" => {
                let v = need(&mut i)?;
                a.codes = v
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "--days" => a.days = need(&mut i)?.parse().context("--days 需为整数")?,
            "--mc" => a.mc = need(&mut i)?.parse().context("--mc 需为整数")?,
            "--n" => a.n = need(&mut i)?.parse().context("--n 需为整数")?,
            "--step" => a.step = need(&mut i)?.parse().context("--step 需为整数")?,
            "--seed" => a.seed = need(&mut i)?.parse().context("--seed 需为整数")?,
            "--drift-w" => a.drift_w = Some(need(&mut i)?.parse().context("--drift-w 需为小数")?),
            "--vol-mult" => {
                a.vol_mult = Some(need(&mut i)?.parse().context("--vol-mult 需为小数")?)
            }
            "--window" => a.window = Some(need(&mut i)?.parse().context("--window 需为整数")?),
            "--vol-model" => {
                a.vol_model = match need(&mut i)?.as_str() {
                    "garch" => crate::model::VolModel::Garch,
                    "ewma" => crate::model::VolModel::Ewma,
                    other => anyhow::bail!("--vol-model 只支持 garch/ewma: {}", other),
                }
            }
            "--volr-gamma" => {
                a.volr_gamma = Some(need(&mut i)?.parse().context("--volr-gamma 需为小数")?)
            }
            "--asym" => a.asym_on = Some(true),
            "--conformal" => a.conformal = true,
            "--legacy" => a.legacy = true,
            other => anyhow::bail!("backtest 未知参数: {}", other),
        }
        i += 1;
    }
    if a.codes.is_empty() {
        // 默认读持仓表
        let list = crate::cli::load_holdings(&std::path::PathBuf::from("holdings.csv"))
            .context("未给 --codes 且读 holdings.csv 失败")?;
        a.codes = list.into_iter().map(|h| h.code).collect();
    }
    if a.codes.is_empty() {
        anyhow::bail!("backtest 需要至少一个代码（--codes 或 holdings.csv）");
    }
    Ok(a)
}
