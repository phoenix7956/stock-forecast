//! stock-forecast：持仓个股未来 N 个交易日的价格分布预测。
//!
//! 数据层（data.rs / calendar.rs）与参数解析（cli.rs）为前序刀交付，
//! 本文件负责把它们接到模型层（model.rs）与报告输出层（report.rs）。
//!
//! CLI 参数（保留前序刀全部行为，未删任何参数）：
//!   --codes <逗号分隔>       需要拉取的股票代码
//!   --holdings <csv路径>      持仓表 code,name,cost,qty
//!   --outdir <目录>           输出目录（默认 out）
//!   --days <n>                未来交易日天数（默认 10）
//!   --mc <n>                  蒙特卡洛路径数（默认 20000）
//!   --baseline auto|<日期>    基线日模式

mod backtest;
mod calendar;
mod cli;
mod data;
mod fear;
mod model;
mod report;
mod forecast;
mod server;

use anyhow::{bail, Context, Result};
use chrono::Local;

use cli::{holdings_map, load_holdings, load_index, load_stock, parse_args, today_str};
use model::build_forecast;
use report::{ReportItem, ReportMeta};

fn main() {
    // server 子命令: 起本地 Web 应用 (浏览器版)
    if std::env::args().nth(1).as_deref() == Some("server") {
        let port = std::env::args().nth(3).unwrap_or_else(|| "8090".into());
        let port: u16 = port.parse().unwrap_or(8090);
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(server::start("127.0.0.1", port));
        return;
    }
    // backtest 子命令: 滚动起点回测预测精度 (--legacy 跑旧口径做对照)
    if std::env::args().nth(1).as_deref() == Some("backtest") {
        let argv: Vec<String> = std::env::args().skip(2).collect();
        let r = backtest::parse(&argv).and_then(|a| backtest::run(&a));
        if let Err(e) = r {
            eprintln!("[backtest] 失败: {:#}", e);
            std::process::exit(1);
        }
        return;
    }
    if let Err(e) = run() {
        eprintln!("[stock-forecast] 失败: {:#}", e);
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args = parse_args()?;
    println!("[stock-forecast] 参数: codes={:?} holdings={:?} outdir={} days={} mc={} baseline={}",
        args.codes,
        args.holdings,
        args.outdir.display(),
        args.days,
        args.mc,
        args.baseline,
    );
    if let Some(s) = args.seed {
        println!("[stock-forecast] seed={}", s);
    }

    // ---- 持仓表 ----
    let holdings = match &args.holdings {
        Some(p) => load_holdings(p)?,
        None => Vec::new(),
    };
    let hmap = holdings_map(&holdings);

    // ---- 指数（上证）作为 β 基准 ----
    let index_code = "sh000001";
    let index = load_index(index_code, 320).context("拉取上证指数日K失败")?;
    println!(
        "[stock-forecast] 指数 {} 取数 {} 根，最后一根 {}",
        index_code,
        index.len(),
        index.last().map(|b| b.date.clone()).unwrap_or_default()
    );

    // ---- 逐只股票取数 + 建模 ----
    let mut items: Vec<ReportItem> = Vec::new();
    let mut baseline_date: Option<String> = None;

    for (i, code) in args.codes.iter().enumerate() {
        let sd = load_stock(code, args.days, &args.baseline, &hmap)
            .with_context(|| format!("加载股票 {} 失败", code))?;
        println!(
            "[stock-forecast] {} {} 数据根数 {} 最后一根K {} 收盘 {} | 基线日 {} 基线收盘 {} | 未来 {} 个交易日 {:?} | 快照 {:?}",
            sd.code,
            sd.full_code,
            sd.bars.len(),
            sd.bars.last().map(|b| b.date.clone()).unwrap_or_default(),
            sd.bars.last().map(|b| b.close).unwrap_or(0.0),
            sd.baseline.date,
            sd.baseline.close,
            sd.future_days.len(),
            sd.future_days,
            sd.spot.as_ref().map(|s| (s.0.clone(), s.1.clone(), s.2))
        );

        match &baseline_date {
            None => baseline_date = Some(sd.baseline.date.clone()),
            Some(b) => {
                if b != &sd.baseline.date {
                    bail!(
                        "各股票基线日不一致: {} vs {}（{}）",
                        b,
                        sd.baseline.date,
                        sd.code
                    );
                }
            }
        }

        let name = sd
            .holding
            .as_ref()
            .map(|h| h.name.clone())
            .unwrap_or_else(|| sd.code.clone());
        let holding = sd.holding.as_ref().map(|h| (h.cost, h.qty));

        let fc = build_forecast(
            &sd.code,
            &name,
            &sd.bars,
            &index,
            &sd.baseline.date,
            sd.baseline.close,
            &sd.future_days,
            args.mc,
            args.seed.unwrap_or(42).wrapping_add(i as u64 * 7919),
            holding,
            false,
        );
        println!(
            "[stock-forecast] {} ATR14={:.4} ({:.2}%) β={:.3} R²={:.3} σ年化={:.1}%",
            fc.code,
            fc.atr14,
            fc.atr_pct * 100.0,
            fc.beta,
            fc.r2,
            fc.sigma_annual * 100.0
        );

        items.push(ReportItem {
            forecast: fc,
            holding,
        });
    }

    if items.is_empty() {
        bail!("没有可预测的标的");
    }

    let baseline_date = baseline_date.unwrap();
    let meta = ReportMeta {
        baseline_date: baseline_date.clone(),
        data_source: "腾讯行情前复权日 K（web.ifzq.gtimg.cn/appstock/app/fqkline/get）".to_string(),
        mc_paths: args.mc,
        days: args.days,
        variant_main: 'A',
        index_code: index_code.to_string(),
        beta_window: model::BETA_WINDOW,
        kappa: model::KAPPA,
        generated_at: format!("{} {}", today_str(), Local::now().format("%H:%M:%S")),
    };

    let md_path = report::write_markdown(&args.outdir, &meta, &items)?;
    let csv_path = report::write_csv(&args.outdir, &meta, &items)?;

    println!("[stock-forecast] 完成，输出:");
    println!("  Markdown: {}", md_path.display());
    println!("  CSV     : {}", csv_path.display());
    Ok(())
}
