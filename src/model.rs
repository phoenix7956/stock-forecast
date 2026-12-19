//! 模型层：技术指标（MA / MACD / RSI / Wilder ATR14）、β OLS 回归、
//! OU 均值回复蒙特卡洛（A/B/C 三变体）。
//!
//! 口径铁律（对应上一轮验收 FAIL 的三条）：
//!   1) ATR 只用 Wilder RMA 平滑，seed = 前 14 根 TR 的 SMA；
//!      TR = max(high-low, |high-prev_close|, |low-prev_close|)；
//!      ATR 只用基线日及之前的 K 计算，绝不混入未来预测数据。
//!   2) 实测（rows）与预测（forecast）严格分离：实测日期全部 <= 基线日，
//!      预测日期全部 > 基线日，两张表不出现同一日期。
//!   3) 最高/最低价路径自洽：每日 close 由路径推进得到，high/low 由当日
//!      close 叠加 ATR 派生的日内影线生成，并强制
//!      high >= max(open, close)、low <= min(open, close)、high >= low、
//!      close ∈ [low, high]；区间最高 >= 区间最高 close 且 >= 基线收盘，
//!      区间最低 <= 区间最低 close 且 <= 基线收盘。违反一律 assert 报错。

use crate::data::Bar;

/// OU 均值回复速度（估计失败时的回退值；正常路径用 estimate_ou 从数据估）
pub const KAPPA: f64 = 0.056;
/// 年化换算用的交易日数
pub const TRADING_DAYS_PER_YEAR: f64 = 244.0;
/// β 回归窗口（交易日）
pub const BETA_WINDOW: usize = 120;
/// EWMA (RiskMetrics) 波动率衰减因子
pub const EWMA_LAMBDA: f64 = 0.94;
/// OU 参数估计窗口（交易日）
pub const OU_WINDOW: usize = 120;
/// OU 漂移收缩系数（2026-12-06 回测标定：w=0 最优，见 backtest；0 = OU 锚定基线价）
pub const DRIFT_W: f64 = 0.0;
/// 波动率整体倍率（2026-12-06 回测标定，校准 P25~P75 覆盖率到 ≈50%）
pub const VOL_MULT: f64 = 1.3;
/// 波动率模型选择：GARCH(1,1)（默认）或 EWMA 期限结构（回退/对照）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolModel {
    Ewma,
    Garch,
}
/// 生产路径使用的波动率模型
pub const VOL_MODEL: VolModel = VolModel::Garch;
/// Student-t 自由度 ν 收缩先验与伪样本数：矩估计在 120 样本窗口下噪声大，向厚尾先验收缩
pub const NU_PRIOR: f64 = 8.0;
pub const NU_PRIOR_N: f64 = 30.0;
/// OU κ 估计收缩伪样本数（向回退值 KAPPA 收缩，防 OLS 外推噪声）
pub const KAPPA_PRIOR_N: f64 = 40.0;
/// GARCH(1,1) (α, β) 收缩先验（日频股票典型值）与伪样本数
pub const GARCH_ALPHA_PRIOR: f64 = 0.07;
pub const GARCH_BETA_PRIOR: f64 = 0.88;
pub const GARCH_PRIOR_N: f64 = 60.0;
/// 量比→波动率通道强度 γ：σ_eff = σ·clamp(量比^γ, 0.85, 1.25)，0 = 关闭
/// （量比 = 当日量/前 20 日均量；实测对 10 日 |收益| 的 IC≈+0.12，对方向 IC≈-0.04，只调波动不调方向）
pub const VOLR_GAMMA: f64 = 0.0;
/// 上下行不对称开关：σ下/σ上 由残差估计（log 空间向 1 收缩，伪样本 30，夹 [0.7, 1.4]）。
/// 2026-12-09 诊断：本持仓残差正偏（妖股脉冲上涨），σ下/σ上≈0.85~1.07，上行波动更大。
pub const ASYM_ON: bool = false;

/// 模型可调配置（生产用默认常量，回测可用命令行覆盖做 A/B）
#[derive(Debug, Clone, Copy)]
pub struct ModelCfg {
    pub vol_model: VolModel,
    pub volr_gamma: f64,
    pub asym_on: bool,
}
impl Default for ModelCfg {
    fn default() -> Self {
        ModelCfg { vol_model: VOL_MODEL, volr_gamma: VOLR_GAMMA, asym_on: ASYM_ON }
    }
}

// ---------------------------------------------------------------------------
// 一、基础序列工具
// ---------------------------------------------------------------------------

/// 简单移动平均；不足 p 根的位置为 None。
pub fn sma_series(v: &[f64], p: usize) -> Vec<Option<f64>> {
    let n = v.len();
    let mut out = vec![None; n];
    if p == 0 || n < p {
        return out;
    }
    let mut sum = 0.0;
    for i in 0..n {
        sum += v[i];
        if i >= p {
            sum -= v[i - p];
        }
        if i + 1 >= p {
            out[i] = Some(sum / p as f64);
        }
    }
    out
}

/// EMA（alpha = 2/(p+1)），seed = 前 p 个值的 SMA；不足 p 根为 None。
pub fn ema_series(v: &[f64], p: usize) -> Vec<Option<f64>> {
    let n = v.len();
    let mut out = vec![None; n];
    if p == 0 || n < p {
        return out;
    }
    let alpha = 2.0 / (p as f64 + 1.0);
    let seed: f64 = v[..p].iter().sum::<f64>() / p as f64;
    let mut e = seed;
    out[p - 1] = Some(e);
    for i in p..n {
        e = alpha * v[i] + (1.0 - alpha) * e;
        out[i] = Some(e);
    }
    out
}

/// 真实波幅 TR：max(high-low, |high-prev_close|, |low-prev_close|)。
/// 第一根无 prev_close，退化为 high-low。
pub fn true_range(bars: &[Bar]) -> Vec<f64> {
    let mut out = Vec::with_capacity(bars.len());
    for (i, b) in bars.iter().enumerate() {
        let tr = if i == 0 {
            b.high - b.low
        } else {
            let pc = bars[i - 1].close;
            (b.high - b.low)
                .max((b.high - pc).abs())
                .max((b.low - pc).abs())
        };
        out.push(tr);
    }
    out
}

/// Wilder ATR：RMA(TR, n)，alpha = 1/n，seed = 前 n 根 TR 的 SMA。
pub fn wilder_atr(bars: &[Bar], n: usize) -> Vec<Option<f64>> {
    let m = bars.len();
    let mut out = vec![None; m];
    if n == 0 || m < n {
        return out;
    }
    let tr = true_range(bars);
    let seed: f64 = tr[..n].iter().sum::<f64>() / n as f64;
    let mut prev = seed;
    out[n - 1] = Some(prev);
    for i in n..m {
        prev = (prev * (n as f64 - 1.0) + tr[i]) / n as f64;
        out[i] = Some(prev);
    }
    out
}

/// Wilder RSI(n)。
pub fn rsi_series(closes: &[f64], n: usize) -> Vec<Option<f64>> {
    let m = closes.len();
    let mut out = vec![None; m];
    if n == 0 || m <= n {
        return out;
    }
    let mut gain = 0.0;
    let mut loss = 0.0;
    for i in 1..=n {
        let d = closes[i] - closes[i - 1];
        if d >= 0.0 {
            gain += d;
        } else {
            loss -= d;
        }
    }
    let mut ag = gain / n as f64;
    let mut al = loss / n as f64;
    out[n] = Some(rsi_from(ag, al));
    for i in (n + 1)..m {
        let d = closes[i] - closes[i - 1];
        let (g, l) = if d >= 0.0 { (d, 0.0) } else { (0.0, -d) };
        ag = (ag * (n as f64 - 1.0) + g) / n as f64;
        al = (al * (n as f64 - 1.0) + l) / n as f64;
        out[i] = Some(rsi_from(ag, al));
    }
    out
}

fn rsi_from(ag: f64, al: f64) -> f64 {
    if al == 0.0 {
        100.0
    } else {
        100.0 - 100.0 / (1.0 + ag / al)
    }
}

/// 分位数（输入须已升序排序），线性插值。
pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let p = p.clamp(0.0, 1.0);
    let pos = p * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
    }
}

// ---------------------------------------------------------------------------
// 一·五、精度增强：厚尾 / 波动率聚集 / OU 参数估计 / 涨跌停
// ---------------------------------------------------------------------------

/// 板块单日涨跌停幅度（2020-08 后注册制口径）：
///   创业板 300/301、科创板 688/689、科创板ETF 588 → ±20%；北交所 43/83/87/88/920 → ±30%；其余主板 ±10%。
/// 不处理 ST ±5%（持仓表不带 ST 标记，从名称判断不可靠）。
pub fn price_limit(code: &str) -> f64 {
    let c = code
        .trim_start_matches("sh")
        .trim_start_matches("sz")
        .trim_start_matches("bj");
    if c.starts_with("300") || c.starts_with("301") || c.starts_with("588") || c.starts_with("688") || c.starts_with("689") {
        0.20
    } else if c.starts_with("43") || c.starts_with("83") || c.starts_with("87")
        || c.starts_with("88") || c.starts_with("920")
    {
        0.30
    } else {
        0.10
    }
}

/// EWMA (RiskMetrics) 当前波动率：σ²_t = λσ²_{t-1} + (1-λ)r²_t，seed = 前 20 个 r² 均值。
/// 比等权窗口标准差更贴近"现在"的波动状态（波动率聚集）。
pub fn ewma_sigma(rets: &[f64], lambda: f64) -> f64 {
    if rets.is_empty() {
        return 0.0;
    }
    let seed_n = rets.len().min(20);
    let mut v: f64 = rets[..seed_n].iter().map(|r| r * r).sum::<f64>() / seed_n as f64;
    for r in &rets[seed_n..] {
        v = lambda * v + (1.0 - lambda) * r * r;
    }
    v.sqrt()
}

/// GARCH(1,1) 拟合结果（方差靶向 + (α,β) 收缩先验）。
/// 前瞻方差期限结构：h_k = σ²_unc + (α+β)^(k-1)·(h_1 − σ²_unc)，
/// 近期冲击大时前几天波动高、随后按 persistence 衰减回无条件方差——
/// 比 EWMA λ^t 插值多了「冲击强度 α·e²」项，对暴涨暴跌后的波动放大更敏感。
#[derive(Debug, Clone, Copy)]
#[derive(serde::Serialize)]
pub struct GarchFit {
    pub alpha: f64,
    pub beta: f64,
    /// ω = (1−α−β)·σ²_unc（方差靶向）
    pub omega: f64,
    /// 无条件方差（样本方差）
    pub var_unc: f64,
    /// 一步前瞻方差 h_{T+1}
    pub h_next: f64,
    /// α+β（持续性；越接近 1 波动冲击衰减越慢）
    pub persistence: f64,
}

impl GarchFit {
    /// 第 k 步（k>=1）前瞻日波动率
    pub fn sigma_at(&self, k: usize) -> f64 {
        let p = self.persistence.powi(k as i32 - 1);
        (self.var_unc + p * (self.h_next - self.var_unc)).max(1e-12).sqrt()
    }
    /// 整体缩放波动率水平（量比通道用）：方差乘 f²
    pub fn scaled(&self, f: f64) -> GarchFit {
        let f2 = f * f;
        GarchFit {
            alpha: self.alpha,
            beta: self.beta,
            omega: self.omega * f2,
            var_unc: self.var_unc * f2,
            h_next: self.h_next * f2,
            persistence: self.persistence,
        }
    }
}

/// ln Γ(x)，Lanczos 近似（ asym 去漂移项需要 E|t_ν| ）
fn ln_gamma(x: f64) -> f64 {
    const C: [f64; 9] = [
        0.9999999999998099, 676.5203681218851, -1259.1392167224028, 771.3234287776531,
        -176.6150291621406, 12.507343278686905, -0.13857109526572012, 9.984369578019572e-6,
        1.5056327351493116e-7,
    ];
    if x < 0.5 {
        return std::f64::consts::PI.ln() - (std::f64::consts::PI * x).sin().ln() - ln_gamma(1.0 - x);
    }
    let z = x - 1.0;
    let mut acc = C[0];
    for (i, c) in C.iter().enumerate().skip(1) {
        acc += c / (z + i as f64);
    }
    let t = z + 7.5;
    0.9189385332046727 + (z + 0.5) * t.ln() - t + acc.ln()
}

/// 标准化 Student-t（单位方差）的 E|e|；ν>=30 按正态 √(2/π)
pub fn expected_abs_t(nu: f64) -> f64 {
    if nu >= 30.0 {
        return 0.7978845608028654;
    }
    // E|t_ν| = √ν·Γ((ν-1)/2)/(√π·Γ(ν/2))，再乘标准化因子 √((ν-2)/ν)
    let e_raw = ((nu / 2.0).ln() + ln_gamma((nu - 1.0) / 2.0)
        - 0.5 * std::f64::consts::PI.ln() - ln_gamma(nu / 2.0))
    .exp();
    e_raw * ((nu - 2.0) / nu).sqrt()
}

/// 二维 Nelder-Mead（GARCH 拟合用；f 不可行域返回 INF 即天然屏障）
fn nelder_mead_2d(f: impl Fn(f64, f64) -> f64, x0: f64, y0: f64) -> (f64, f64) {
    let mut sp = [(x0, y0), (x0 + 0.05, y0), (x0, y0 + 0.05)];
    let mut fv = [f(sp[0].0, sp[0].1), f(sp[1].0, sp[1].1), f(sp[2].0, sp[2].1)];
    for _ in 0..300 {
        let mut idx = [0usize, 1, 2];
        idx.sort_by(|&i, &j| fv[i].partial_cmp(&fv[j]).unwrap_or(std::cmp::Ordering::Equal));
        let (b, s, w) = (idx[0], idx[1], idx[2]);
        if (fv[w] - fv[b]).abs() < 1e-8 {
            break;
        }
        let cx = (sp[b].0 + sp[s].0) / 2.0;
        let cy = (sp[b].1 + sp[s].1) / 2.0;
        let (rx, ry) = (cx + (cx - sp[w].0), cy + (cy - sp[w].1));
        let fr = f(rx, ry);
        if fr < fv[b] {
            let (ex, ey) = (cx + 2.0 * (rx - cx), cy + 2.0 * (ry - cy));
            let fe = f(ex, ey);
            if fe < fr {
                sp[w] = (ex, ey);
                fv[w] = fe;
            } else {
                sp[w] = (rx, ry);
                fv[w] = fr;
            }
        } else if fr < fv[s] {
            sp[w] = (rx, ry);
            fv[w] = fr;
        } else {
            let (kx, ky) = (cx + 0.5 * (sp[w].0 - cx), cy + 0.5 * (sp[w].1 - cy));
            let fk = f(kx, ky);
            if fk < fv[w] {
                sp[w] = (kx, ky);
                fv[w] = fk;
            } else {
                for i in [s, w] {
                    sp[i] = ((sp[i].0 + sp[b].0) / 2.0, (sp[i].1 + sp[b].1) / 2.0);
                    fv[i] = f(sp[i].0, sp[i].1);
                }
            }
        }
    }
    let mut bi = 0;
    for i in 1..3 {
        if fv[i] < fv[bi] {
            bi = i;
        }
    }
    sp[bi]
}

/// GARCH(1,1) 准 MLE：方差靶向（ω = (1−α−β)·σ²_样本）降为 (α,β) 二维，
/// Nelder-Mead 最小化高斯 NLL；随后 (α,β) 向先验 (0.07, 0.88) 收缩（伪样本 60），
/// 防 120 样本窗口拟合噪声。不收敛 / 不优于常数方差模型时返回 None（回退 EWMA）。
pub fn garch_fit(rets: &[f64]) -> Option<GarchFit> {
    let n = rets.len();
    if n < 40 {
        return None;
    }
    let mean = rets.iter().sum::<f64>() / n as f64;
    let var_unc = rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1) as f64;
    if var_unc <= 1e-14 {
        return None;
    }

    let nll = |a: f64, b: f64| -> f64 {
        if a < 1e-6 || b < 0.0 || a > 0.5 || a + b > 0.999 {
            return f64::INFINITY;
        }
        let omega = (1.0 - a - b) * var_unc;
        let mut h = var_unc;
        let mut s = 0.0;
        for r in rets {
            let e = r - mean;
            s += 0.5 * (h.ln() + e * e / h);
            h = omega + a * e * e + b * h;
            if h <= 1e-14 || !h.is_finite() {
                return f64::INFINITY;
            }
        }
        s
    };

    let (a0, b0) = nelder_mead_2d(nll, 0.08, 0.86);
    let nll_fit = nll(a0, b0);
    // 常数方差参照模型 NLL：h 恒为 var_unc 时 Σ e²/h = n−1
    let nll_const = 0.5 * (n as f64) * var_unc.ln() + 0.5 * (n - 1) as f64;
    if !nll_fit.is_finite() || nll_fit >= nll_const - 1e-9 {
        return None;
    }

    // (α,β) 向先验收缩
    let w = n as f64;
    let alpha = (w * a0 + GARCH_PRIOR_N * GARCH_ALPHA_PRIOR) / (w + GARCH_PRIOR_N);
    let beta = (w * b0 + GARCH_PRIOR_N * GARCH_BETA_PRIOR) / (w + GARCH_PRIOR_N);
    let persistence = alpha + beta;
    let omega = (1.0 - persistence) * var_unc;
    // 用收缩后参数重放方差序列，取一步前瞻 h_{T+1}；夹在 [0.25, 4]×σ²_unc 防极端冲击
    let mut h = var_unc;
    for r in rets {
        let e = r - mean;
        h = omega + alpha * e * e + beta * h;
    }
    if h <= 1e-14 || !h.is_finite() {
        return None;
    }
    let h_next = h.clamp(0.25 * var_unc, 4.0 * var_unc);
    Some(GarchFit {
        alpha,
        beta,
        omega,
        var_unc,
        h_next,
        persistence,
    })
}

/// ν 矩估计向厚尾先验收缩：ν' = (n·ν + k·ν_prior)/(n+k)；ν≥30（≈正态）不收缩。
pub fn shrink_nu(nu: f64, n: usize) -> f64 {
    if nu >= 30.0 {
        return 30.0;
    }
    let w = n as f64;
    (w * nu + NU_PRIOR_N * NU_PRIOR) / (w + NU_PRIOR_N)
}

/// Student-t 自由度矩估计：由超额峰度 k → ν = 6/k + 4，夹 [4, 30]。
/// k <= 0（不比正态厚尾）时给 30（student_t 内部按正态处理）。
pub fn estimate_nu(rets: &[f64]) -> f64 {
    let n = rets.len();
    if n < 30 {
        return 30.0;
    }
    let mean = rets.iter().sum::<f64>() / n as f64;
    let mut m2 = 0.0;
    let mut m4 = 0.0;
    for r in rets {
        let d = r - mean;
        m2 += d * d;
        m4 += d * d * d * d;
    }
    m2 /= n as f64;
    m4 /= n as f64;
    if m2 <= 0.0 {
        return 30.0;
    }
    let kurt = m4 / (m2 * m2) - 3.0;
    if kurt <= 0.05 {
        30.0
    } else {
        (6.0 / kurt + 4.0).clamp(4.0, 30.0)
    }
}

/// OU 参数估计：对 x_t = a + b·x_{t-1} 做 OLS，κ = 1−b，μ = a/(1−b)。
/// 估计不稳（b 越界 / κ 越界 / μ 距现价过远）时回退 (fb_kappa, fb_mu)。
pub fn estimate_ou(closes: &[f64], window: usize, fb_kappa: f64, fb_mu: f64, s0: f64) -> (f64, f64) {
    let n = closes.len().min(window);
    if n < 40 {
        return (fb_kappa, fb_mu);
    }
    let x = &closes[closes.len() - n..];
    let m = (n - 1) as f64;
    let mean_prev: f64 = x[..n - 1].iter().sum::<f64>() / m;
    let mean_next: f64 = x[1..].iter().sum::<f64>() / m;
    let mut sxy = 0.0;
    let mut sxx = 0.0;
    for i in 1..n {
        let dp = x[i - 1] - mean_prev;
        sxy += dp * (x[i] - mean_next);
        sxx += dp * dp;
    }
    if sxx <= 0.0 {
        return (fb_kappa, fb_mu);
    }
    let b = sxy / sxx;
    let a = mean_next - b * mean_prev;
    if b <= 0.0 || b >= 1.0 {
        return (fb_kappa, fb_mu);
    }
    let kappa = 1.0 - b;
    let mu = a / (1.0 - b);
    if !(0.002..0.6).contains(&kappa) {
        return (fb_kappa, fb_mu);
    }
    // μ 距基线价 ±40% 以外视为估计失真（强趋势股 OLS 外推不靠谱）
    if s0 > 0.0 && !(mu > 0.6 * s0 && mu < 1.4 * s0) {
        return (fb_kappa, fb_mu);
    }
    // κ 向回退值收缩（伪样本 KAPPA_PRIOR_N），抑制小窗 OLS 噪声
    let w = n as f64;
    let kappa = (w * kappa + KAPPA_PRIOR_N * fb_kappa) / (w + KAPPA_PRIOR_N);
    (kappa, mu)
}

// ---------------------------------------------------------------------------
// 二、实测表（日期全部 <= 基线日）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
#[derive(serde::Serialize)]
pub struct MeasuredRow {
    pub date: String,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    pub ma5: Option<f64>,
    pub ma10: Option<f64>,
    pub ma20: Option<f64>,
    pub ma60: Option<f64>,
    pub dif: Option<f64>,
    pub dea: Option<f64>,
    pub hist: Option<f64>,
    pub rsi14: Option<f64>,
    pub ret20: Option<f64>,
}

/// 计算全部技术指标行（与 bars 一一对应）。
pub fn compute_measured_rows(bars: &[Bar]) -> Vec<MeasuredRow> {
    let closes: Vec<f64> = bars.iter().map(|b| b.close).collect();
    let ma5 = sma_series(&closes, 5);
    let ma10 = sma_series(&closes, 10);
    let ma20 = sma_series(&closes, 20);
    let ma60 = sma_series(&closes, 60);
    let atr14 = wilder_atr(bars, 14);
    let rsi14 = rsi_series(&closes, 14);

    // MACD(12,26,9)
    let e12 = ema_series(&closes, 12);
    let e26 = ema_series(&closes, 26);
    let mut dif: Vec<Option<f64>> = vec![None; closes.len()];
    for i in 0..closes.len() {
        if let (Some(a), Some(b)) = (e12[i], e26[i]) {
            dif[i] = Some(a - b);
        }
    }
    // DEA = EMA9(DIF)，DIF 自 index 25 起连续
    let start = 25usize;
    let mut dea: Vec<Option<f64>> = vec![None; closes.len()];
    if closes.len() > start {
        let dif_tail: Vec<f64> = dif[start..].iter().map(|x| x.unwrap()).collect();
        let dea_tail = ema_series(&dif_tail, 9);
        for (j, v) in dea_tail.iter().enumerate() {
            dea[start + j] = *v;
        }
    }
    let mut hist: Vec<Option<f64>> = vec![None; closes.len()];
    for i in 0..closes.len() {
        if let (Some(d), Some(e)) = (dif[i], dea[i]) {
            hist[i] = Some(2.0 * (d - e));
        }
    }

    let mut ret20: Vec<Option<f64>> = vec![None; closes.len()];
    for i in 20..closes.len() {
        if closes[i - 20] != 0.0 {
            ret20[i] = Some(closes[i] / closes[i - 20] - 1.0);
        }
    }

    let _ = atr14; // ATR 只在模型层使用，实测表不列 ATR 列

    bars.iter()
        .enumerate()
        .map(|(i, b)| MeasuredRow {
            date: b.date.clone(),
            open: b.open,
            high: b.high,
            low: b.low,
            close: b.close,
            volume: b.volume,
            ma5: ma5[i],
            ma10: ma10[i],
            ma20: ma20[i],
            ma60: ma60[i],
            dif: dif[i],
            dea: dea[i],
            hist: hist[i],
            rsi14: rsi14[i],
            ret20: ret20[i],
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 三、β（OLS 回归）与 σ
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BetaStats {
    /// 个股日收益对上证指数日收益的 OLS 斜率
    pub beta: f64,
    /// 回归截距（日频 α）
    pub alpha: f64,
    /// 判定系数 R²
    pub r2: f64,
    /// 实际使用的配对样本数
    pub window: usize,
    /// 个股日收益标准差
    pub sigma_stock_daily: f64,
    /// 个股日收益年化标准差 = sigma * sqrt(244)
    pub sigma_stock_annual: f64,
    /// 指数日收益标准差
    pub sigma_index_daily: f64,
    /// 回归残差标准差
    pub sigma_resid_daily: f64,
    /// 个股最近 20 日收盘均值（OU 目标 μ 的回退值）
    pub mu20: f64,
    /// 指数最近 20 日收盘均值（指数 OU 目标回退值）
    pub index_mu20: f64,
    /// 残差 Student-t 自由度（厚尾矩估计；>=30 ≈ 正态）
    pub resid_nu: f64,
    /// 指数收益 Student-t 自由度
    pub index_nu: f64,
    /// 残差 EWMA 当前波动率（波动率聚集，RiskMetrics λ=0.94）
    pub sigma_resid_ewma: f64,
    /// 指数收益 EWMA 当前波动率
    pub sigma_index_ewma: f64,
    /// 个股 OU 估计（κ, μ），失败回退 (KAPPA, mu20)
    pub ou_kappa: f64,
    pub ou_mu: f64,
    /// 指数 OU 估计（κ, μ）
    pub index_kappa: f64,
    pub index_ou_mu: f64,
    /// 残差收益 GARCH(1,1) 拟合（None = 拟合失败，回退 EWMA 期限结构）
    pub garch_resid: Option<GarchFit>,
    /// 指数收益 GARCH(1,1) 拟合
    pub garch_idx: Option<GarchFit>,
    /// 上下行不对称：σ下/σ上 比值（log 空间向 1 收缩后）。1 = 对称
    pub down_mult: f64,
}

/// 对个股日收益与上证指数日收益做 OLS 回归（窗口 = 最近 window 个交易日）。
pub fn ols_beta(stock: &[Bar], index: &[Bar], window: usize) -> BetaStats {
    let mut idx_map: std::collections::HashMap<&str, f64> = std::collections::HashMap::new();
    for b in index {
        idx_map.insert(b.date.as_str(), b.close);
    }
    let mut pairs: Vec<(f64, f64)> = Vec::new(); // (个股收益, 指数收益)
    for i in 1..stock.len() {
        let ds = &stock[i].date;
        let dp = &stock[i - 1].date;
        if let (Some(&cs), Some(&cp)) = (idx_map.get(ds.as_str()), idx_map.get(dp.as_str())) {
            if cp == 0.0 || stock[i - 1].close == 0.0 {
                continue;
            }
            let rs = stock[i].close / stock[i - 1].close - 1.0;
            let ri = cs / cp - 1.0;
            pairs.push((rs, ri));
        }
    }
    let win = if window == 0 || pairs.is_empty() {
        pairs.len()
    } else {
        window.min(pairs.len())
    };
    let used = &pairs[pairs.len() - win..];

    let n = used.len() as f64;
    let mean_s = used.iter().map(|p| p.0).sum::<f64>() / n;
    let mean_i = used.iter().map(|p| p.1).sum::<f64>() / n;
    let mut sxy = 0.0;
    let mut sxx = 0.0;
    let mut syy = 0.0;
    for (s, i) in used {
        let ds = s - mean_s;
        let di = i - mean_i;
        sxy += ds * di;
        sxx += di * di;
        syy += ds * ds;
    }
    let beta = if sxx > 0.0 { sxy / sxx } else { 0.0 };
    let alpha = mean_s - beta * mean_i;
    let r2 = if sxx > 0.0 && syy > 0.0 {
        (sxy * sxy) / (sxx * syy)
    } else {
        0.0
    };
    let var_s = if used.len() > 1 {
        syy / (n - 1.0)
    } else {
        0.0
    };
    let var_i = if used.len() > 1 {
        used.iter().map(|p| p.1 - mean_i).map(|d| d * d).sum::<f64>() / (n - 1.0)
    } else {
        0.0
    };
    let sigma_stock_daily = var_s.sqrt();
    let sigma_index_daily = var_i.sqrt();
    let mut resid_var = 0.0;
    for (s, i) in used {
        let e = s - (alpha + beta * i);
        resid_var += e * e;
    }
    let sigma_resid_daily = if used.len() > 1 {
        (resid_var / (n - 1.0)).sqrt()
    } else {
        0.0
    };

    let mu20 = stock
        .iter()
        .rev()
        .take(20)
        .map(|b| b.close)
        .sum::<f64>()
        / (stock.len().min(20)) as f64;
    let index_mu20 = index
        .iter()
        .rev()
        .take(20)
        .map(|b| b.close)
        .sum::<f64>()
        / (index.len().min(20)) as f64;

    // ---- 精度增强参数（2026-12-06）----
    // 残差/指数收益序列（与回归同窗）
    let resid_rets: Vec<f64> = used.iter().map(|(s, i)| s - (alpha + beta * i)).collect();
    let idx_rets: Vec<f64> = used.iter().map(|p| p.1).collect();
    let stock_closes: Vec<f64> = stock.iter().map(|b| b.close).collect();
    let index_closes: Vec<f64> = index.iter().map(|b| b.close).collect();
    let s0 = stock.last().map(|b| b.close).unwrap_or(mu20);
    let i0 = index.last().map(|b| b.close).unwrap_or(index_mu20);
    let (ou_kappa, ou_mu) = estimate_ou(&stock_closes, OU_WINDOW, KAPPA, mu20, s0);
    let (index_kappa, index_ou_mu) = estimate_ou(&index_closes, OU_WINDOW, KAPPA, index_mu20, i0);

    BetaStats {
        beta,
        alpha,
        r2,
        window: used.len(),
        sigma_stock_daily,
        sigma_stock_annual: sigma_stock_daily * TRADING_DAYS_PER_YEAR.sqrt(),
        sigma_index_daily,
        sigma_resid_daily,
        mu20,
        index_mu20,
        resid_nu: shrink_nu(estimate_nu(&resid_rets), used.len()),
        index_nu: shrink_nu(estimate_nu(&idx_rets), used.len()),
        sigma_resid_ewma: ewma_sigma(&resid_rets, EWMA_LAMBDA),
        sigma_index_ewma: ewma_sigma(&idx_rets, EWMA_LAMBDA),
        ou_kappa,
        ou_mu,
        index_kappa,
        index_ou_mu,
        garch_resid: garch_fit(&resid_rets),
        garch_idx: garch_fit(&idx_rets),
        down_mult: estimate_down_mult(&resid_rets),
    }
}

/// 上下行不对称 ρ = σ下/σ上（残差下行半标准差 / 上行半标准差），
/// log 空间向 1 收缩（伪样本 30），夹 [0.7, 1.4]。样本不足或退化时回 1（对称）。
pub fn estimate_down_mult(resid: &[f64]) -> f64 {
    let nd = resid.iter().filter(|r| **r < 0.0).count();
    let nu_ = resid.len() - nd;
    if nd < 15 || nu_ < 15 {
        return 1.0;
    }
    let sd2 = resid.iter().filter(|r| **r < 0.0).map(|r| r * r).sum::<f64>() / nd as f64;
    let su2 = resid.iter().filter(|r| **r >= 0.0).map(|r| r * r).sum::<f64>() / nu_ as f64;
    if sd2 <= 1e-14 || su2 <= 1e-14 {
        return 1.0;
    }
    let rho = (sd2 / su2).sqrt();
    let w = resid.len() as f64;
    let shrunk = ((w * rho.ln()) / (w + 30.0)).exp(); // log 空间向 1 收缩
    shrunk.clamp(0.7, 1.4)
}

// ---------------------------------------------------------------------------
// 四、随机数（自实现，不引入额外依赖）
// ---------------------------------------------------------------------------

pub struct Rng {
    s: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng { s: seed | 1 }
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.s;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.s = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }
    /// [0,1) 均匀分布
    pub fn uniform(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64)
    }
    /// 标准正态（Box-Muller）
    pub fn normal(&mut self) -> f64 {
        let mut u1 = self.uniform();
        if u1 < 1e-12 {
            u1 = 1e-12;
        }
        let u2 = self.uniform();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
    /// Gamma(shape, scale=1)，Marsaglia–Tsang。shape<1 时用 "shape+1 再乘 U^(1/shape)" 降阶。
    pub fn gamma(&mut self, shape: f64) -> f64 {
        if shape < 1.0 {
            let u = self.uniform();
            return self.gamma(shape + 1.0) * u.powf(1.0 / shape);
        }
        let d = shape - 1.0 / 3.0;
        let c = 1.0 / (9.0 * d).sqrt();
        loop {
            let x = self.normal();
            let v = 1.0 + c * x;
            if v <= 0.0 {
                continue;
            }
            let v = v * v * v;
            let u = self.uniform().max(1e-300);
            if u < 1.0 - 0.0331 * x.powi(4) {
                return d * v;
            }
            if u.ln() < 0.5 * x * x + d * (1.0 - v + v.ln()) {
                return d * v;
            }
        }
    }
    /// 标准化 Student-t（单位方差）。ν >= 30 直接按正态（与估计端 clamp 一致）。
    pub fn student_t(&mut self, nu: f64) -> f64 {
        if nu >= 30.0 {
            return self.normal();
        }
        let z = self.normal();
        // χ²(ν) = 2·Gamma(ν/2)
        let chi2 = 2.0 * self.gamma(nu / 2.0);
        let t = z / (chi2 / nu).sqrt();
        // 缩放到单位方差（t 分布方差 = ν/(ν-2)）
        t * ((nu - 2.0) / nu).sqrt()
    }
}

// ---------------------------------------------------------------------------
// 五、蒙特卡洛
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
#[derive(serde::Serialize)]
pub struct ForecastRow {
    pub date: String,
    pub close_p25: f64,
    pub close_p50: f64,
    pub close_p75: f64,
    pub high_p50: f64,
    pub low_p50: f64,
    /// 当日最高/最低 按同分位取 (high_p25/p50/p75), 保证每个价格档的最高 ≥ 该档收盘。
    /// 2026-12-04 修: 原来只取 high_p50, 而 close_p75 来自更高档路径, 出现 "最高 4.131 < P75 收盘 4.226"
    /// 的口径错配。改成同分位三档后逐档自洽。
    pub high_p25: f64,
    pub high_p75: f64,
    pub low_p25: f64,
    pub low_p75: f64,
}

#[derive(Debug, Clone)]
#[derive(serde::Serialize)]
pub struct PeriodStats {
    /// 10 日区间最高价：路径内所有 high 的最大值（均值 / P75）
    pub high_mean: f64,
    pub high_p75: f64,
    /// 10 日区间最低价：路径内所有 low 的最小值（均值 / P25）
    pub low_mean: f64,
    pub low_p25: f64,
    /// 期末收盘 P25 / P50 / P75
    pub final_p25: f64,
    pub final_p50: f64,
    pub final_p75: f64,
}

/// 路径概率统计（由蒙特卡洛路径逐条计数得出，非正态近似）
#[derive(Debug, Clone)]
#[derive(serde::Serialize)]
pub struct ProbStats {
    /// 期末收盘 > 基线收盘 S 的概率
    pub p_close_up: f64,
    /// 期末收盘 < 基线收盘 S 的概率
    pub p_close_down: f64,
    /// 10 日区间内最高价曾触及 S+1xATR 的概率
    pub p_touch_up1: f64,
    /// 10 日区间内最高价曾触及 S+2xATR 的概率
    pub p_touch_up2: f64,
    /// 10 日区间内最低价曾跌破 S-1xATR 的概率
    pub p_touch_dn1: f64,
    /// 10 日区间内最低价曾跌破 S-2xATR 的概率
    pub p_touch_dn2: f64,
    /// 期末收盘 > S+1xATR 的概率
    pub p_final_up1: f64,
    /// 期末收盘 < S-1xATR 的概率
    pub p_final_dn1: f64,
    /// 期末收盘期望值
    pub exp_final: f64,
    /// 期末收益期望（相对基线收盘，%）
    pub exp_return_pct: f64,
    /// 10 日内最大回撤（收盘口径）均值（%，负值）
    pub dd_mean_pct: f64,
    /// 10 日内最大回撤 P25（%，负值 = 较差的 25% 情形）
    pub dd_p25_pct: f64,
}

#[derive(Debug, Clone)]
#[derive(serde::Serialize)]
pub struct VariantResult {
    /// 'A' / 'B' / 'C'
    pub key: char,
    pub label: String,
    pub rows: Vec<ForecastRow>,
    pub period: PeriodStats,
    /// 路径概率统计
    pub prob: ProbStats,
}

/// 单只股票的完整预测结果
#[derive(Debug, Clone)]
#[derive(serde::Serialize)]
pub struct StockForecast {
    pub code: String,
    pub name: String,
    pub baseline_date: String,
    pub baseline_close: f64,
    /// Wilder ATR14（只用 <= 基线日的 K）
    pub atr14: f64,
    /// ATR14 占基线收盘百分比
    pub atr_pct: f64,
    pub beta: f64,
    pub r2: f64,
    pub alpha: f64,
    pub sigma_daily: f64,
    pub sigma_annual: f64,
    pub mu20: f64,
    pub beta_window: usize,
    /// 实测行（日期全部 <= 基线日）
    pub measured: Vec<MeasuredRow>,
    /// 主变体（A）的路径概率统计
    pub prob: ProbStats,
    /// 基线日技术面状态
    pub trend: TrendState,
    /// 最新可得 K 的日期与收盘（基线日之后 = 预测兑现度对照）
    pub latest_date: String,
    pub latest_close: f64,
    /// 变体 A / B / C
    pub variants: Vec<VariantResult>,
    /// 关键位：(标签, 价格)
    pub key_levels: Vec<(String, f64)>,
    /// 持仓（可选）
    pub holding: Option<(f64, f64)>, // (cost, qty)
    /// 残差 Student-t 自由度（厚尾程度；>=30 ≈ 正态）
    pub resid_nu: f64,
    /// 残差 EWMA 当前波动率（相对 sigma_daily 可看出近期波动放大/收敛）
    pub sigma_now: f64,
}

/// 由 <= 基线日的数据组装模拟参数。
/// legacy=true 复现旧口径（正态 + 常数σ + 固定κ + μ20 + 无涨跌停），供回测 A/B 对照。
/// vol_model 选择波动率期限结构来源：Garch = GARCH(1,1) 前瞻（拟合失败自动回退 EWMA）。
pub fn build_sim_params(code: &str, base_bars: &[Bar], index: &[Bar], baseline_close: f64, legacy: bool, window: usize, cfg: &ModelCfg) -> (BetaStats, SimParams, f64) {
    let stats = ols_beta(base_bars, index, window);
    let atr14 = wilder_atr(base_bars, 14)
        .last()
        .copied()
        .flatten()
        .expect("ATR14 不可用（样本不足 14 根）");
    let idx0 = index.last().map(|b| b.close).unwrap_or(stats.index_mu20);

    // 量比通道：当日量 / 前 20 日均量（不含当日），σ 乘 clamp(量比^γ, 0.85, 1.25)
    let nb = base_bars.len();
    let volr = if nb > 21 {
        let ma20: f64 = base_bars[nb - 21..nb - 1].iter().map(|b| b.volume).sum::<f64>() / 20.0;
        if ma20 > 0.0 { base_bars[nb - 1].volume / ma20 } else { 1.0 }
    } else {
        1.0
    };
    let volr_f = if cfg.volr_gamma > 0.0 {
        volr.powf(cfg.volr_gamma).clamp(0.85, 1.25)
    } else {
        1.0
    };

    let params = if legacy {
        SimParams {
            s0: baseline_close,
            mu_stock: stats.mu20,
            idx0,
            mu_idx: stats.index_mu20,
            beta: stats.beta,
            sig_resid0: stats.sigma_resid_daily,
            sig_resid_lr: stats.sigma_resid_daily,
            sig_idx0: stats.sigma_index_daily,
            sig_idx_lr: stats.sigma_index_daily,
            atr: atr14,
            nu_stock: 30.0,
            nu_index: 30.0,
            kappa_stock: KAPPA,
            kappa_idx: KAPPA,
            limit: 0.9,
            drift_w: 1.0,
            vol_mult: 1.0,
            garch_resid: None,
            garch_idx: None,
            down_mult: 1.0,
            asym_mean_adj: 0.0,
        }
    } else {
        // EWMA 当前波动率夹在 [0.5×, 2×] 长期波动内，防极端样本把起点打到失真
        let lr = stats.sigma_resid_daily;
        let sr0 = stats.sigma_resid_ewma.clamp(0.5 * lr, 2.0 * lr);
        let ilr = stats.sigma_index_daily;
        let si0 = stats.sigma_index_ewma.clamp(0.5 * ilr, 2.0 * ilr);
        let (garch_resid, garch_idx) = match cfg.vol_model {
            VolModel::Garch => (stats.garch_resid, stats.garch_idx),
            VolModel::Ewma => (None, None),
        };
        // 不对称：ρ̃=σ下/σ上；去漂移修正 = 0.5·E|t(ν)|·(1/ρ̃ − ρ̃)
        let dm = if cfg.asym_on { stats.down_mult } else { 1.0 };
        let asym_adj = if dm != 1.0 {
            0.5 * expected_abs_t(stats.resid_nu) * (1.0 / dm - dm)
        } else {
            0.0
        };
        SimParams {
            s0: baseline_close,
            mu_stock: stats.ou_mu,
            idx0,
            mu_idx: stats.index_ou_mu,
            beta: stats.beta,
            sig_resid0: sr0 * volr_f,
            sig_resid_lr: lr * volr_f,
            sig_idx0: si0,
            sig_idx_lr: ilr,
            atr: atr14,
            nu_stock: stats.resid_nu,
            nu_index: stats.index_nu,
            kappa_stock: stats.ou_kappa,
            kappa_idx: stats.index_kappa,
            limit: price_limit(code),
            drift_w: DRIFT_W,
            vol_mult: VOL_MULT,
            garch_resid: garch_resid.map(|g| g.scaled(volr_f)),
            garch_idx,
            down_mult: dm,
            asym_mean_adj: asym_adj,
        }
    };
    (stats, params, atr14)
}

/// 一只股票一次蒙特卡洛的全部参数（由 build_sim_params 组装）。
/// legacy=true 时等价于旧口径：正态冲击 + 常数波动率 + 固定 κ + μ20 + 无涨跌停。
#[derive(Debug, Clone)]
pub struct SimParams {
    pub s0: f64,
    pub mu_stock: f64,
    pub idx0: f64,
    pub mu_idx: f64,
    pub beta: f64,
    /// 残差波动率：起始（EWMA 当前）与长期（窗口等权）
    pub sig_resid0: f64,
    pub sig_resid_lr: f64,
    /// 指数波动率：起始 / 长期
    pub sig_idx0: f64,
    pub sig_idx_lr: f64,
    pub atr: f64,
    /// 个股残差 / 指数收益的 Student-t 自由度（>=30 ≈ 正态）
    pub nu_stock: f64,
    pub nu_index: f64,
    /// OU 回归速度（数据估计，失败回退 KAPPA）
    pub kappa_stock: f64,
    pub kappa_idx: f64,
    /// 单日涨跌停幅度（legacy 给 0.9 ≈ 不限制）
    pub limit: f64,
    /// OU 漂移收缩系数：μ_eff = S0 + drift_w·(μ − S0)。回测显示均值回复拉力
    /// 在下跌窗口是主要方向性误差来源，收缩到 <1 可显著纠偏。
    pub drift_w: f64,
    /// 波动率整体倍率（校准 P25~P75 覆盖率用）
    pub vol_mult: f64,
    /// 残差/指数 GARCH(1,1) 拟合（Some 时代替 EWMA λ^t 期限结构）
    pub garch_resid: Option<GarchFit>,
    pub garch_idx: Option<GarchFit>,
    /// 上下行不对称 σ下/σ上（1 = 对称）
    pub down_mult: f64,
    /// 不对称引入的漂移修正（减回去保持零均值）
    pub asym_mean_adj: f64,
}

/// 变体 A：OU 锚定基线（drift_w 收缩后的 μ_eff）+ β×指数 + 厚尾残差（主推，回测最优）
/// 变体 B：零漂移无锚定 + β×指数 + 厚尾残差（对照：没有锚会怎样）
/// 变体 C：旧口径对照（调用方传 legacy 参数：正态 + 常数σ + 指数随机游走）
pub fn simulate_variant(
    variant: char,
    paths: u64,
    days: usize,
    dates: &[String],
    p: &SimParams,
    seed: u64,
) -> VariantResult {
    let s0 = p.s0;
    let atr = p.atr;
    assert!(days > 0, "模拟天数必须 > 0");
    assert!(dates.len() >= days, "未来交易日数量不足: {} < {}", dates.len(), days);

    let n_paths = paths.max(1) as usize;
    let mut closes: Vec<Vec<f64>> = vec![Vec::with_capacity(n_paths); days];
    let mut highs: Vec<Vec<f64>> = vec![Vec::with_capacity(n_paths); days];
    let mut lows: Vec<Vec<f64>> = vec![Vec::with_capacity(n_paths); days];
    let mut path_highs: Vec<f64> = Vec::with_capacity(n_paths);
    let mut path_lows: Vec<f64> = Vec::with_capacity(n_paths);
    let mut final_closes: Vec<f64> = Vec::with_capacity(n_paths);
    // ---- 概率统计：路径计数法（非正态近似）----
    let up1 = s0 + atr;
    let up2 = s0 + 2.0 * atr;
    let dn1 = s0 - atr;
    let dn2 = s0 - 2.0 * atr;
    let mut n_close_up = 0usize;
    let mut n_close_dn = 0usize;
    let mut n_touch_up1 = 0usize;
    let mut n_touch_up2 = 0usize;
    let mut n_touch_dn1 = 0usize;
    let mut n_touch_dn2 = 0usize;
    let mut n_final_up1 = 0usize;
    let mut n_final_dn1 = 0usize;
    let mut drawdowns: Vec<f64> = Vec::with_capacity(n_paths);

    let mut rng = Rng::new(seed);

    for _ in 0..n_paths {
        let mut x = s0;
        let mut idx = p.idx0;
        let mut open = s0; // 第一天开盘 = 基线收盘（不预测跳空）
        let mut path_high = f64::MIN;
        let mut path_low = f64::MAX;
        let mut path_min_close = f64::MAX;

        for t in 0..days {
            // 波动率期限结构：GARCH(1,1) 前瞻（h_k = σ²_unc + (α+β)^(k-1)·(h_1−σ²_unc)）；
            // 拟合缺失时回退 EWMA 插值：σ_t = σ_长期 + (σ_EWMA当前 − σ_长期)·λ^t。
            // 近期暴涨暴跌后前几天波动大、随后回归常态；旧口径常数 σ 会把前几日的风险摊平到全程
            let lam_t = EWMA_LAMBDA.powi(t as i32);
            let sig_idx_t = match &p.garch_idx {
                Some(g) => g.sigma_at(t + 1) * p.vol_mult,
                None => (p.sig_idx_lr + (p.sig_idx0 - p.sig_idx_lr) * lam_t) * p.vol_mult,
            };
            let sig_res_t = match &p.garch_resid {
                Some(g) => g.sigma_at(t + 1) * p.vol_mult,
                None => (p.sig_resid_lr + (p.sig_resid0 - p.sig_resid_lr) * lam_t) * p.vol_mult,
            };

            // ---- 指数推进（Student-t 厚尾创新；OU 目标同样向基线收缩）----
            let e_i = rng.student_t(p.nu_index);
            let mu_idx_eff = p.idx0 + p.drift_w * (p.mu_idx - p.idx0);
            let idx_next = if variant == 'C' {
                // 指数随机游走
                idx * (1.0 + sig_idx_t * e_i)
            } else {
                // 指数 OU（κ 数据估计）
                idx + p.kappa_idx * (mu_idx_eff - idx) + sig_idx_t * idx * e_i
            };
            let r_idx = idx_next / idx - 1.0;
            idx = idx_next;

            // ---- 个股推进（厚尾创新 + 上下行不对称 + 涨跌停截断）----
            let mut e_s = rng.student_t(p.nu_stock);
            if p.down_mult != 1.0 {
                // 下行日 σ×ρ̃、上行日 σ/ρ̃（方差近似守恒），减去引入的漂移保持零均值
                let s = if e_s < 0.0 { p.down_mult } else { 1.0 / p.down_mult };
                e_s = s * e_s - p.asym_mean_adj;
            }
            // OU 目标向基线价收缩（drift_w），纠均值回复过强导致的方向性偏差
            let mu_eff = p.s0 + p.drift_w * (p.mu_stock - p.s0);
            let drift_rel = match variant {
                'A' => p.kappa_stock * (mu_eff - x) / x,
                _ => 0.0, // B: 零漂移无锚定; C: 零漂移（旧口径参数由调用方传入）
            };
            let mut r = drift_rel + p.beta * r_idx + sig_res_t * e_s;
            // 涨跌停截断：单日收益物理上不可能越过 ±limit（旧口径只拦 -0.9 硬底）
            r = r.clamp(-p.limit, p.limit);
            let close = x * (1.0 + r);

            // ---- 日内影线（由 close 出发叠加 ATR 派生）----
            let z_h = 0.5 * rng.normal().abs();
            let z_l = 0.5 * rng.normal().abs();
            let mut high = close + z_h * atr;
            let mut low = close - z_l * atr;
            if high < open {
                high = open;
            }
            if low > open {
                low = open;
            }
            if high < close {
                high = close;
            }
            if low > close {
                low = close;
            }
            // 影线同样不得越过涨跌停（close/open 已在板内，夹紧不会破坏自洽）
            let hi_cap = open * (1.0 + p.limit);
            let lo_cap = open * (1.0 - p.limit);
            if high > hi_cap {
                high = hi_cap;
            }
            if low < lo_cap {
                low = lo_cap;
            }
            if high < low {
                std::mem::swap(&mut high, &mut low);
            }
            // 约束自洽（FAIL-3 落点）
            assert!(
                high >= low && high >= open && high >= close && low <= open && low <= close,
                "路径约束违反: open={} high={} low={} close={}",
                open,
                high,
                low,
                close
            );

            closes[t].push(close);
            highs[t].push(high);
            lows[t].push(low);
            if high > path_high {
                path_high = high;
            }
            if low < path_low {
                path_low = low;
            }

            if close < path_min_close {
                path_min_close = close;
            }
            open = close;
            x = close;
        }
        // 区间最高 >= 基线收盘、区间最低 <= 基线收盘
        assert!(path_high >= s0, "区间最高 {} < 基线收盘 {}", path_high, s0);
        assert!(path_low <= s0, "区间最低 {} > 基线收盘 {}", path_low, s0);
        path_highs.push(path_high);
        path_lows.push(path_low);
        final_closes.push(x);

        if x > s0 {
            n_close_up += 1;
        } else {
            n_close_dn += 1;
        }
        if path_high >= up1 {
            n_touch_up1 += 1;
        }
        if path_high >= up2 {
            n_touch_up2 += 1;
        }
        if path_low <= dn1 {
            n_touch_dn1 += 1;
        }
        if path_low <= dn2 {
            n_touch_dn2 += 1;
        }
        if x > up1 {
            n_final_up1 += 1;
        }
        if x < dn1 {
            n_final_dn1 += 1;
        }
        drawdowns.push(path_min_close / s0 - 1.0);
    }

    let mut rows = Vec::with_capacity(days);
    for t in 0..days {
        let mut c = closes[t].clone();
        let mut h = highs[t].clone();
        let mut l = lows[t].clone();
        c.sort_by(|a, b| a.partial_cmp(b).unwrap());
        h.sort_by(|a, b| a.partial_cmp(b).unwrap());
        l.sort_by(|a, b| a.partial_cmp(b).unwrap());
        rows.push(ForecastRow {
            date: dates[t].clone(),
            close_p25: percentile(&c, 0.25),
            close_p50: percentile(&c, 0.50),
            close_p75: percentile(&c, 0.75),
            high_p50: percentile(&h, 0.50),
            low_p50: percentile(&l, 0.50),
            high_p25: percentile(&h, 0.25),
            high_p75: percentile(&h, 0.75),
            low_p25: percentile(&l, 0.25),
            low_p75: percentile(&l, 0.75),
        });
    }
    let mut ph = path_highs.clone();
    let mut pl = path_lows.clone();
    let mut fc = final_closes.clone();
    ph.sort_by(|a, b| a.partial_cmp(b).unwrap());
    pl.sort_by(|a, b| a.partial_cmp(b).unwrap());
    fc.sort_by(|a, b| a.partial_cmp(b).unwrap());

    let period = PeriodStats {
        high_mean: ph.iter().sum::<f64>() / ph.len() as f64,
        high_p75: percentile(&ph, 0.75),
        low_mean: pl.iter().sum::<f64>() / pl.len() as f64,
        low_p25: percentile(&pl, 0.25),
        final_p25: percentile(&fc, 0.25),
        final_p50: percentile(&fc, 0.50),
        final_p75: percentile(&fc, 0.75),
    };

    // ---- 概率统计装配 ----
    let np = n_paths as f64;
    let mut dds = drawdowns.clone();
    dds.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let exp_final = fc.iter().sum::<f64>() / fc.len() as f64;
    let prob = ProbStats {
        p_close_up: n_close_up as f64 / np,
        p_close_down: n_close_dn as f64 / np,
        p_touch_up1: n_touch_up1 as f64 / np,
        p_touch_up2: n_touch_up2 as f64 / np,
        p_touch_dn1: n_touch_dn1 as f64 / np,
        p_touch_dn2: n_touch_dn2 as f64 / np,
        p_final_up1: n_final_up1 as f64 / np,
        p_final_dn1: n_final_dn1 as f64 / np,
        exp_final,
        exp_return_pct: if s0 != 0.0 { (exp_final / s0 - 1.0) * 100.0 } else { 0.0 },
        dd_mean_pct: dds.iter().sum::<f64>() / dds.len() as f64 * 100.0,
        dd_p25_pct: percentile(&dds, 0.25) * 100.0,
    };

    // 区间最高/最低 必须与区间收盘自洽（FAIL-3 落点）
    let max_close_p50 = rows.iter().map(|r| r.close_p50).fold(f64::MIN, f64::max);
    let min_close_p50 = rows.iter().map(|r| r.close_p50).fold(f64::MAX, f64::min);
    assert!(
        period.high_mean >= max_close_p50,
        "区间最高 {} < 区间最高收盘 {}",
        period.high_mean,
        max_close_p50
    );
    assert!(
        period.low_mean <= min_close_p50,
        "区间最低 {} > 区间最低收盘 {}",
        period.low_mean,
        min_close_p50
    );

    let label = match variant {
        'A' => "A：OU 锚定基线 + β×指数 + 厚尾t + GARCH波动 + 涨跌停",
        'B' => "B：零漂移无锚定 + β×指数 + 厚尾t + GARCH波动",
        'C' => "C：旧口径对照（正态 + 常数σ + μ20漂移 + 无涨跌停）",
        _ => "未知变体",
    };
    VariantResult {
        key: variant,
        label: label.to_string(),
        rows,
        period,
        prob,
    }
}

/// 组装单只股票的完整预测结果（三变体全跑）。
/// legacy=true 复现旧口径（仅供回测对照，生产路径恒 false）。
#[allow(clippy::too_many_arguments)]
pub fn build_forecast(
    code: &str,
    name: &str,
    bars: &[Bar],
    index: &[Bar],
    baseline_date: &str,
    baseline_close: f64,
    future_dates: &[String],
    paths: u64,
    seed: u64,
    holding: Option<(f64, f64)>,
    legacy: bool,
) -> StockForecast {
    // 只取 <= 基线日的 K 作为实测与指标来源（FAIL-1/FAIL-2 落点）
    let base_idx = bars
        .iter()
        .position(|b| b.date == baseline_date)
        .expect("基线日不在日K序列中");
    let base_bars = &bars[..=base_idx];
    let all_rows = compute_measured_rows(base_bars);
    let measured: Vec<MeasuredRow> = all_rows.iter().rev().take(20).rev().cloned().collect();
    for r in &measured {
        assert!(
            r.date.as_str() <= baseline_date,
            "实测表出现晚于基线日的日期: {} > {}",
            r.date,
            baseline_date
        );
    }
    let atr_series = wilder_atr(base_bars, 14);
    let atr14 = atr_series[base_idx]
        .expect("ATR14 不可用（样本不足 14 根）");
    let atr_pct = if baseline_close != 0.0 { atr14 / baseline_close } else { 0.0 };
    let trend = trend_state(&measured, atr_pct);
    let (latest_date, latest_close) = bars
        .last()
        .map(|b| (b.date.clone(), b.close))
        .unwrap_or_else(|| (baseline_date.to_string(), baseline_close));

    // 指数同样截断到 <= 基线日（修前视泄漏：旧口径 index_mu20 用了基线日后的指数收盘）
    let index_trunc: Vec<Bar> = index
        .iter()
        .filter(|b| b.date.as_str() <= baseline_date)
        .cloned()
        .collect();
    let (stats, sim, _) = build_sim_params(code, base_bars, &index_trunc, baseline_close, legacy, BETA_WINDOW, &ModelCfg::default());
    // 变体 C 恒为旧口径对照（即使生产路径 legacy=false）
    let (_, sim_c, _) = build_sim_params(code, base_bars, &index_trunc, baseline_close, true, BETA_WINDOW, &ModelCfg::default());

    let days = future_dates.len();
    let va = simulate_variant(
        'A',
        paths,
        days,
        future_dates,
        &sim,
        seed.wrapping_mul(3).wrapping_add(11),
    );
    let vb = simulate_variant(
        'B',
        paths,
        days,
        future_dates,
        &sim,
        seed.wrapping_mul(3).wrapping_add(22),
    );
    let vc = simulate_variant(
        'C',
        paths,
        days,
        future_dates,
        &sim_c,
        seed.wrapping_mul(3).wrapping_add(33),
    );

    let key_levels = vec![
        ("S-2×ATR".to_string(), baseline_close - 2.0 * atr14),
        ("S-1×ATR".to_string(), baseline_close - atr14),
        ("基线收盘 S".to_string(), baseline_close),
        ("S+1×ATR".to_string(), baseline_close + atr14),
        ("S+2×ATR".to_string(), baseline_close + 2.0 * atr14),
    ];

    StockForecast {
        code: code.to_string(),
        name: name.to_string(),
        baseline_date: baseline_date.to_string(),
        baseline_close,
        atr14,
        atr_pct,
        beta: stats.beta,
        r2: stats.r2,
        alpha: stats.alpha,
        sigma_daily: stats.sigma_stock_daily,
        sigma_annual: stats.sigma_stock_annual,
        mu20: stats.mu20,
        beta_window: stats.window,
        measured,
        prob: va.prob.clone(),
        trend,
        latest_date,
        latest_close,
        variants: vec![va, vb, vc],
        key_levels,
        holding,
        resid_nu: stats.resid_nu,
        // σ现：GARCH 一步前瞻优先，回退 EWMA 当前值（与模拟内期限结构口径一致）
        sigma_now: sim
            .garch_resid
            .map(|g| g.sigma_at(1))
            .unwrap_or(sim.sig_resid0),
    }
}


// ---------------------------------------------------------------------------
// 六、技术面状态（供报告解读层使用）
// ---------------------------------------------------------------------------

/// 基线日技术面状态
#[derive(Debug, Clone)]
#[derive(serde::Serialize)]
pub struct TrendState {
    pub close: f64,
    pub ma5: Option<f64>,
    pub ma20: Option<f64>,
    pub ma60: Option<f64>,
    pub dif: Option<f64>,
    pub dea: Option<f64>,
    pub hist: Option<f64>,
    pub hist_prev: Option<f64>,
    pub rsi14: Option<f64>,
    pub ret20: Option<f64>,
    pub above_ma20: Option<bool>,
    pub above_ma60: Option<bool>,
    pub bull_stack: bool,
    pub bear_stack: bool,
    pub macd_state: String,
    pub macd_hist_state: String,
    pub rsi_zone: String,
    pub trend_text: String,
    pub vol_text: String,
}

/// 由实测行（末行 = 基线日）推导技术面状态描述。
pub fn trend_state(measured: &[MeasuredRow], atr_pct: f64) -> TrendState {
    let last = measured.last().expect("实测表为空，无法判定技术面状态");
    let prev = if measured.len() >= 2 { measured.get(measured.len() - 2) } else { None };
    let close = last.close;
    let ma5 = last.ma5;
    let ma20 = last.ma20;
    let ma60 = last.ma60;
    let above_ma20 = ma20.map(|m| close >= m);
    let above_ma60 = ma60.map(|m| close >= m);
    let bull_stack = match (ma5, ma20, ma60) {
        (Some(a), Some(b), Some(c)) => close >= a && a > b && b > c,
        _ => false,
    };
    let bear_stack = match (ma5, ma20, ma60) {
        (Some(a), Some(b), Some(c)) => close <= a && a < b && b < c,
        _ => false,
    };
    let macd_state = match (last.dif, last.dea) {
        (Some(d), Some(e)) if d > e && d > 0.0 => "零轴上金叉（DIF>DEA>0）".to_string(),
        (Some(d), Some(e)) if d > e => "零轴下水下金叉（DIF>DEA，仍在零轴下）".to_string(),
        (Some(d), Some(e)) if d < e && d < 0.0 => "零轴下死叉（DIF<DEA<0）".to_string(),
        (Some(_), Some(_)) => "零轴上死叉（DIF<DEA）".to_string(),
        _ => "MACD 数据不足".to_string(),
    };
    let macd_hist_state = match (last.hist, prev.and_then(|p| p.hist)) {
        (Some(h), Some(hp)) if h > hp => "MACD 柱走强".to_string(),
        (Some(h), Some(hp)) if h < hp => "MACD 柱走弱".to_string(),
        _ => "MACD 柱持平".to_string(),
    };
    let rsi_zone = match last.rsi14 {
        Some(r) if r >= 70.0 => "超买（RSI>=70）".to_string(),
        Some(r) if r >= 60.0 => "偏强（60<=RSI<70）".to_string(),
        Some(r) if r >= 40.0 => "中性（40<=RSI<60）".to_string(),
        Some(r) if r >= 30.0 => "偏弱（30<=RSI<40）".to_string(),
        Some(_r) => "超卖（RSI<30）".to_string(),
        None => "RSI 数据不足".to_string(),
    };
    let trend_text = match (above_ma20, above_ma60) {
        (Some(true), Some(true)) => "价格站上 MA20 与 MA60，中期结构偏强".to_string(),
        (Some(false), Some(false)) => "价格在 MA20 与 MA60 之下，中期结构偏弱".to_string(),
        _ => "价格夹在 MA20 与 MA60 之间，方向未定".to_string(),
    };
    let vol_text = if atr_pct >= 0.08 {
        format!("高波动：日均真实波幅 {:.1}% 价格，1 个 ATR 的日内摆动即超过 ±8%", atr_pct * 100.0)
    } else if atr_pct >= 0.05 {
        format!("中等波动：日均真实波幅 {:.1}% 价格", atr_pct * 100.0)
    } else {
        format!("低波动：日均真实波幅 {:.1}% 价格", atr_pct * 100.0)
    };
    TrendState {
        close,
        ma5,
        ma20,
        ma60,
        dif: last.dif,
        dea: last.dea,
        hist: last.hist,
        hist_prev: prev.and_then(|p| p.hist),
        rsi14: last.rsi14,
        ret20: last.ret20,
        above_ma20,
        above_ma60,
        bull_stack,
        bear_stack,
        macd_state,
        macd_hist_state,
        rsi_zone,
        trend_text,
        vol_text,
    }
}
