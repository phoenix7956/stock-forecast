//! CLI：参数解析 + 基线日判定 + 数据拉取 + 输出打印 + 数据落盘。
//!
//! 参数：
//!   --codes <逗号分隔>       需要拉取的股票代码（裸代码，自动映射 sh/sz）
//!   --holdings <csv路径>      持仓表，格式 code,name,cost,qty
//!   --outdir <目录>           数据输出目录
//!   --days <n>                未来交易日天数（默认 10）
//!   --mc <n>                  蒙特卡洛路径数（模型参数，本刀只透传不实现）
//!   --baseline auto|<YYYY-MM-DD>  基线日模式

use anyhow::{Context, Result};
use chrono::{Datelike, Local, NaiveDate, Timelike};
use std::collections::HashMap;
use std::path::PathBuf;

use crate::calendar::next_trading_days;
use crate::data::{fetch_index_daily, fetch_qfq_day, fetch_spot_pair, map_code, Bar};

#[derive(Debug, Clone)]
pub struct Args {
    pub codes: Vec<String>,
    pub holdings: Option<PathBuf>,
    pub outdir: PathBuf,
    pub days: usize,
    pub mc: u64,
    pub baseline: String,
    pub seed: Option<u64>,
}

impl Default for Args {
    fn default() -> Self {
        Args {
            codes: vec![
                "300278".into(),
                "600127".into(),
                "300715".into(),
                "300502".into(),
                "603986".into(),
            ],
            holdings: None,
            outdir: PathBuf::from("out"),
            days: 10,
            mc: 20000,
            baseline: "auto".into(),
            seed: None,
        }
    }
}

pub fn parse_args() -> Result<Args> {
    let mut a = Args::default();
    let argv: Vec<String> = std::env::args().skip(1).collect();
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
            "--holdings" => a.holdings = Some(PathBuf::from(need(&mut i)?)),
            "--outdir" => a.outdir = PathBuf::from(need(&mut i)?),
            "--days" => a.days = need(&mut i)?.parse().context("--days 需为整数")?,
            "--mc" => a.mc = need(&mut i)?.parse().context("--mc 需为整数")?,
            "--baseline" => a.baseline = need(&mut i)?,
            "--seed" => a.seed = Some(need(&mut i)?.parse().context("--seed 需为整数")?),
            "-h" | "--help" => {
                println!("用法: stock_forecast [--codes 300278,600127] [--holdings holdings.csv] [--outdir out] [--days 10] [--mc 20000] [--baseline auto] [--seed 42]");
                std::process::exit(0);
            }
            other => anyhow::bail!("未知参数: {}", other),
        }
        i += 1;
    }
    Ok(a)
}

/// 持仓记录
#[derive(Debug, Clone)]
pub struct Holding {
    pub code: String,
    pub name: String,
    pub cost: f64,
    pub qty: f64,
}

/// 序列化给前端编辑面板用 (持仓行)。
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct HoldingRow {
    pub code: String,
    pub name: String,
}

pub fn load_holdings(path: &PathBuf) -> Result<Vec<Holding>> {
    let mut rdr = csv::Reader::from_path(path)
        .with_context(|| format!("打开持仓文件失败: {}", path.display()))?;
    let headers = rdr
        .headers()
        .with_context(|| format!("读取持仓表头失败: {}", path.display()))?
        .clone();
    // 表头列序 → 索引（csv 1.4 的 StringRecord::get 只接受 usize）
    let col = |name: &str| headers.iter().position(|h| h.trim() == name);
    let i_code = col("code");
    let i_name = col("name");
    let i_cost = col("cost");
    let i_qty = col("qty");
    let mut out = Vec::new();
    for rec in rdr.records() {
        let rec = rec?;
        let get = |i: Option<usize>| -> String {
            i.and_then(|idx| rec.get(idx))
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let code = get(i_code);
        if code.is_empty() {
            continue;
        }
        out.push(Holding {
            code,
            name: get(i_name),
            cost: get(i_cost).parse().unwrap_or(0.0),
            qty: get(i_qty).parse().unwrap_or(0.0),
        });
    }
    Ok(out)
}

/// 把股票写回 csv。供 Web 端「保存」用。
/// Web 编辑面板只发 code,name —— 原文件同 code 行的 cost/qty 要原样保留，别把它们抹掉。
pub fn save_holdings(path: &PathBuf, rows: &[HoldingRow]) -> Result<usize> {
    use std::io::Write;
    std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")))
        .with_context(|| format!("创建持仓目录失败: {}", path.display()))?;
    let old: HashMap<String, (f64, f64)> = load_holdings(path)
        .map(|v| {
            v.into_iter()
                .map(|h| (h.code.clone(), (h.cost, h.qty)))
                .collect()
        })
        .unwrap_or_default();
    let mut f = std::fs::File::create(path)
        .with_context(|| format!("打开持仓文件失败: {}", path.display()))?;
    writeln!(f, "code,name,cost,qty")?;
    for r in rows {
        let code = r.code.trim();
        if code.is_empty() {
            continue; // 空代码跳过, 不算一只票
        }
        let (cost, qty) = old.get(code).copied().unwrap_or((0.0, 0.0));
        writeln!(f, "{},{},{},{}", code, r.name.trim(), cost, qty)?;
    }
    Ok(rows.iter().filter(|r| !r.code.trim().is_empty()).count())
}

/// 基线判定结果
#[derive(Debug, Clone)]
pub struct Baseline {
    pub date: String,
    pub close: f64,
    #[allow(dead_code)]
    pub dropped_today: bool,
    #[allow(dead_code)]
    pub reason: String,
}

/// 基线日判定：
/// - `--baseline auto`：取日 K 最后一根 D。若 D == 本机今天 且 当前时间 < 15:00
///   （当日 K 未收盘完整）→ 丢弃 D，用前一根；否则用 D。
/// - `--baseline YYYY-MM-DD`：显式指定，直接在 bars 中找该日期。
pub fn resolve_baseline(bars: &[Bar], mode: &str) -> Result<Baseline> {
    if bars.is_empty() {
        anyhow::bail!("无 K 线数据，无法判定基线");
    }
    if mode != "auto" {
        let d = NaiveDate::parse_from_str(mode, "%Y-%m-%d")
            .with_context(|| format!("--baseline 日期非法: {}", mode))?;
        let ds = d.format("%Y-%m-%d").to_string();
        let b = bars
            .iter()
            .find(|b| b.date == ds)
            .ok_or_else(|| anyhow::anyhow!("日K中找不到基线日 {}", ds))?;
        return Ok(Baseline {
            date: ds,
            close: b.close,
            dropped_today: false,
            reason: "显式指定".into(),
        });
    }

    let now = Local::now();
    let today = now.format("%Y-%m-%d").to_string();
    let last = bars.last().unwrap();
    let before_close = (now.hour(), now.minute()) < (15, 0);

    if last.date == today && before_close {
        let idx = bars.len() - 2;
        let b = &bars[idx];
        Ok(Baseline {
            date: b.date.clone(),
            close: b.close,
            dropped_today: true,
            reason: format!(
                "最后一根K为今日({})且当前 {}:{:02} 早于15:00，未收盘完整，丢弃改用前一根",
                today,
                now.hour(),
                now.minute()
            ),
        })
    } else {
        Ok(Baseline {
            date: last.date.clone(),
            close: last.close,
            dropped_today: false,
            reason: format!(
                "最后一根K为 {}，非当日未收盘数据，直接采用（当前 {}:{:02}）",
                last.date,
                now.hour(),
                now.minute()
            ),
        })
    }
}

/// 一只股票的完整数据结果
pub struct StockData {
    pub code: String,
    pub full_code: String,
    pub bars: Vec<Bar>,
    pub baseline: Baseline,
    pub future_days: Vec<String>,
    pub spot: Option<(String, String, f64)>,
    pub holding: Option<Holding>,
}

pub fn load_stock(
    raw_code: &str,
    days: usize,
    baseline_mode: &str,
    holdings: &HashMap<String, Holding>,
) -> Result<StockData> {
    let full_code = map_code(raw_code)?;
    let mut bars =
        fetch_qfq_day(raw_code, 320).with_context(|| format!("拉取 {} 日K失败", full_code))?;
    // 一次快照请求两用：当日 K 线 + 展示用实时快照（原来 fetch_spot_bar/fetch_spot 各打一次同一个 URL）。
    let spot_pair = fetch_spot_pair(raw_code);
    // 日K接口在盘中/收盘后数小时内不含"今天"这根K线（时间线停在昨天），
    // 用腾讯实时快照补一根今日Bar，让基线锚在最新交易日；日K已含今天则不动。
    if let Some((_, Some(today_bar))) = &spot_pair {
        if bars.last().map(|b| b.date.as_str()) < Some(today_bar.date.as_str()) {
            bars.push(today_bar.clone());
        }
    }
    let baseline = resolve_baseline(&bars, baseline_mode)?;
    let future_days = next_trading_days(&baseline.date, days)?;
    let spot = spot_pair.map(|(q, _)| q);
    let holding = holdings.get(raw_code).cloned();
    Ok(StockData {
        code: raw_code.to_string(),
        full_code,
        bars,
        baseline,
        future_days,
        spot,
        holding,
    })
}

pub fn holdings_map(list: &[Holding]) -> HashMap<String, Holding> {
    list.iter().map(|h| (h.code.clone(), h.clone())).collect()
}

/// 大盘指数（用于后续模型特征，本刀只取数并打印）
pub fn load_index(code: &str, count: usize) -> Result<Vec<Bar>> {
    fetch_index_daily(code, count)
}

pub fn today_str() -> String {
    let n = Local::now();
    format!("{:04}-{:02}-{:02}", n.year(), n.month(), n.day())
}
