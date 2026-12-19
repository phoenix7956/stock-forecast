//! 本地 Web 服务: axum 起一个端口, 吐单页 HTML + /api/forecast JSON。
//!
//! 形态 (老板 2026-12-03 拍): 浏览器版, 一条命令起服务 → 开浏览器看持仓走势。
//! 数据全来自腾讯行情 (前复权日 K + 实时快照, 无 token)。
//!
//! 用法:
//!   cargo run --bin stock_forecast -- server --port 8090
//!   或: ./target/release/stock_forecast server --port 8090

use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::http::HeaderValue;
use axum::{
    response::{IntoResponse, Json},
    routing::get,
    Router,
};
use tokio::task::spawn_blocking;

use crate::cli::{load_holdings, save_holdings, HoldingRow};
use crate::forecast::forecast_all_holdings;

/// 持仓表路径 (当前目录 holdings.csv)。GET/POST 共用。
const HOLDINGS_PATH: &str = "holdings.csv";

/// /api/forecast 的 30 秒内存缓存（同一组 holdings + days 不用每次重跑 20000 条 MC）。
static FORECAST_CACHE: OnceLock<Mutex<Option<(Instant, usize, serde_json::Value)>>> =
    OnceLock::new();

fn forecast_cache() -> &'static Mutex<Option<(Instant, usize, serde_json::Value)>> {
    FORECAST_CACHE.get_or_init(|| Mutex::new(None))
}

// ---- 持仓 CRUD ----
// 读当前持仓给前端编辑面板。
async fn get_holdings() -> impl IntoResponse {
    match spawn_blocking(|| load_holdings(&std::path::PathBuf::from(HOLDINGS_PATH))).await {
        Ok(Ok(list)) => {
            let rows: Vec<HoldingRow> = list
                .into_iter()
                .map(|h| HoldingRow {
                    code: h.code,
                    name: h.name,
                })
                .collect();
            Json(serde_json::json!({"rows": rows}))
        }
        Ok(Err(e)) => Json(serde_json::json!({"error": format!("{:#}", e)})),
        Err(e) => Json(serde_json::json!({"error": format!("取消: {}", e)})),
    }
}

// 保存持仓 (整表替换)。前端把编辑后的全部行 POST 过来, 写回 csv。
async fn post_holdings(Json(body): Json<serde_json::Value>) -> impl IntoResponse {
    let rows: Vec<HoldingRow> = match body.get("rows") {
        Some(arr) if arr.is_array() => {
            match serde_json::from_value::<Vec<HoldingRow>>(arr.clone()) {
                Ok(v) => v,
                Err(e) => {
                    return Json(serde_json::json!({"error": format!("行格式不对: {}", e)}));
                }
            }
        }
        _ => return Json(serde_json::json!({"error": "缺 rows 数组"})),
    };
    // 闭包要 outlive 当前 fn, 把 rows 拷进闭包
    let rows_owned = rows.clone();
    match spawn_blocking(move || {
        save_holdings(&std::path::PathBuf::from(HOLDINGS_PATH), &rows_owned)
    })
    .await
    {
        Ok(Ok(n)) => {
            // 持仓变了 → 输掉旧缓存
            if let Ok(mut g) = forecast_cache().lock() {
                *g = None;
            }
            Json(serde_json::json!({"ok": true, "saved": n}))
        }
        Ok(Err(e)) => Json(serde_json::json!({"error": format!("{:#}", e)})),
        Err(e) => Json(serde_json::json!({"error": format!("取消: {}", e)})),
    }
}

/// 起服务。host/port 由 main 传入。
pub async fn start(host: &str, port: u16) {
    // 首页: 单页应用 (ECharts 走 CDN)。必须带 Content-Type: text/html,
    // 否则浏览器按 text/plain 把源码当纯文本显示 (不渲染 / 不跑 JS)。
    async fn index() -> impl IntoResponse {
        (
            [
                (
                    axum::http::header::CONTENT_TYPE,
                    HeaderValue::from_static("text/html; charset=utf-8"),
                ),
                (
                    axum::http::header::CACHE_CONTROL,
                    HeaderValue::from_static("no-cache, no-store, must-revalidate"),
                ),
            ],
            include_str!("../web/index.html"),
        )
    }

    // 预测 JSON: 读当前目录 holdings.csv, 逐只拉数据 + 蒙特卡洛。
    // 同步阻塞拉数据, 放 spawn_blocking 不堵主线程。结果缓存 30 秒（POST 持仓会清缓存）;
    // days 由前端 ?days=10|20 传入, 默认 10, 夹 [1, 60]。
    #[derive(serde::Deserialize)]
    struct ForecastQuery {
        days: Option<usize>,
    }
    async fn forecast(
        axum::extract::Query(q): axum::extract::Query<ForecastQuery>,
    ) -> impl IntoResponse {
        let days = q.days.unwrap_or(10).clamp(1, 60);
        if let Ok(g) = forecast_cache().lock() {
            if let Some((t, d, v)) = g.as_ref() {
                if *d == days && t.elapsed() < Duration::from_secs(30) {
                    return Json(v.clone()).into_response();
                }
            }
        }
        let res = spawn_blocking(move || {
            forecast_all_holdings(std::path::Path::new("holdings.csv"), days, 20000, 42)
        })
        .await;
        match res {
            Ok(Ok((meta, forecasts))) => {
                let body = serde_json::json!({"meta": meta, "forecasts": forecasts});
                if let Ok(mut g) = forecast_cache().lock() {
                    *g = Some((Instant::now(), days, body.clone()));
                }
                Json(body).into_response()
            }
            Ok(Err(e)) => {
                let body = serde_json::json!({"error": format!("{:#}", e)});
                Json(body).into_response()
            }
            Err(e) => {
                let body = serde_json::json!({"error": format!("任务取消: {}", e)});
                Json(body).into_response()
            }
        }
    }

    // 指数恐慌择时 JSON：拉 4 个指数 900 根日K 现算 RSI/命中率，10 分钟内存缓存。
    static FEAR_CACHE: std::sync::OnceLock<
        std::sync::Mutex<Option<(std::time::Instant, serde_json::Value)>>,
    > = std::sync::OnceLock::new();
    async fn fear() -> impl IntoResponse {
        let cache = FEAR_CACHE.get_or_init(|| std::sync::Mutex::new(None));
        {
            let g = cache.lock().unwrap();
            if let Some((t, v)) = g.as_ref() {
                if t.elapsed() < std::time::Duration::from_secs(600) {
                    return Json(v.clone()).into_response();
                }
            }
        }
        let res = spawn_blocking(crate::fear::compute_fear).await;
        match res {
            Ok(Ok(v)) => {
                *cache.lock().unwrap() = Some((std::time::Instant::now(), v.clone()));
                Json(v).into_response()
            }
            Ok(Err(e)) => Json(serde_json::json!({"error": format!("{:#}", e)})).into_response(),
            Err(e) => {
                Json(serde_json::json!({"error": format!("任务取消: {}", e)})).into_response()
            }
        }
    }

    let app: Router = Router::new()
        .route("/", get(index))
        .route("/api/forecast", get(forecast))
        .route("/api/fear", get(fear))
        .route("/api/holdings", get(get_holdings).post(post_holdings));

    let addr: SocketAddr = format!("{}:{}", host, port).parse().unwrap_or_else(|_| {
        eprintln!("端口解析失败, 用 127.0.0.1:{}", port);
        std::process::exit(1)
    });
    println!(
        "[stock-forecast web] 启动 http://{}  (读 当前目录 holdings.csv, days=10 mc=20000 seed=42)",
        addr
    );
    axum::serve(
        tokio::net::TcpListener::bind(addr)
            .await
            .unwrap_or_else(|e| {
                eprintln!("绑定 {} 失败: {}", addr, e);
                std::process::exit(1);
            }),
        app,
    )
    .await
    .unwrap_or_else(|e| eprintln!("服务退出: {}", e));
}
