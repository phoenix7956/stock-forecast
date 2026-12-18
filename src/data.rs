//! 数据层：腾讯行情接口取数（前复权日 K / 指数日 K / 实时快照）。
//! 数据源（多源 + 故障切换, 2026-12-04 加）:
//!   日 K（前复权）:
//!     主源 新浪: https://quotes.sina.cn/cn/api/json_v2.php/CN_MarketDataService.getKLineData?symbol={code}&scale=240&ma=no&datalen={count}
//!       返回标准 JSON 数组 [{"day","open","high","low","close","volume"},...]
//!     备源 腾讯: https://web.ifzq.gtimg.cn/appstock/app/fqkline/get?param={code},day,,,{count},qfq
//!       腾讯 WAF 在 2026-12 对部分出口 IP 打 501 → 主源挂了就切这个; 都挂再报。
//!   实时快照       : https://qt.gtimg.cn/q={code}   (GBK 编码)

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

/// 一根日 K 线（价格全部为前复权价，volume 单位=手）
#[derive(Debug, Clone, PartialEq)]
#[derive(serde::Serialize)]
pub struct Bar {
    pub date: String,
    pub open: f64,
    pub close: f64,
    pub high: f64,
    pub low: f64,
    pub volume: f64,
}

fn http_get(url: &str) -> Result<String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) stock-forecast/0.1")
        .build()
        .context("构造 http client 失败")?;
    let resp = client
        .get(url)
        .send()
        .with_context(|| format!("GET 请求失败: {}", url))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("HTTP 状态码异常 {} for {}", status, url);
    }
    let bytes = resp.bytes().with_context(|| format!("读取响应体失败: {}", url))?;
    // 接口返回 UTF-8 JSON
    String::from_utf8(bytes.to_vec()).with_context(|| format!("响应不是合法 UTF-8: {}", url))
}

/// 新浪日 K: 带 Referer/UA, 返回 [{"day","open","high","low","close","volume"},...] (时间升序)。
/// 2026-12-04 起作为主源 (腾讯 ifzq 被 WAF 挡 501)。
fn fetch_sina_day(full: &str, count: usize) -> Result<Vec<Bar>> {
    let url = format!(
        "https://quotes.sina.cn/cn/api/json_v2.php/CN_MarketDataService.getKLineData?symbol={}&scale=240&ma=no&datalen={}",
        full, count
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 stock-forecast/0.1")
        .default_headers(
            reqwest::header::HeaderMap::from_iter(
                [
                    (
                        reqwest::header::REFERER,
                        "https://finance.sina.com.cn".parse().unwrap(),
                    ),
                    (
                        reqwest::header::USER_AGENT,
                        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36".parse().unwrap(),
                    ),
                ]
                .iter()
                .cloned()
                .collect::<std::vec::Vec<_>>()
                .into_iter()
            ),
        )
        .build()
        .context("构造 http client 失败")?;
    let text = client
        .get(&url)
        .send()
        .with_context(|| format!("新浪日K 请求失败: {}", url))?
        .error_for_status()
        .with_context(|| format!("新浪日K HTTP 异常: {}", url))?
        .text()
        .with_context(|| format!("读取新浪日K响应失败: {}", url))?;
    let arr: Vec<Value> =
        serde_json::from_str(&text).with_context(|| format!("解析新浪日K JSON 失败: {}...", text.chars().take(200).collect::<String>()))?;
    let mut bars = Vec::with_capacity(arr.len());
    for r in &arr {
        let date = r.get("day").and_then(|x| x.as_str()).unwrap_or("").to_string();
        if date.is_empty() {
            continue;
        }
        let p = |k: &str| -> f64 {
            r.get(k).and_then(|x| x.as_str()).and_then(|s| s.parse::<f64>().ok())
                .or_else(|| r.get(k).and_then(|x| x.as_f64()))
                .unwrap_or(0.0)
        };
        bars.push(Bar {
            date,
            open: p("open"),
            close: p("close"),
            high: p("high"),
            low: p("low"),
            volume: p("volume"),
        });
    }
    if bars.is_empty() {
        bail!("{} 新浪日K返回 0 根", full);
    }
    Ok(bars)
}

/// 裸代码 -> 带市场前缀的完整代码。
/// 规则：6 开头 -> sh；0/3 开头 -> sz；其余报错。
/// 已带 sh/sz 前缀的原样返回（例如 sh000001 上证指数）。
pub fn map_code(code: &str) -> Result<String> {
    let c = code.trim();
    if c.len() > 2 && (c.starts_with("sh") || c.starts_with("sz") || c.starts_with("bj")) {
        return Ok(c.to_ascii_lowercase());
    }
    let first = c.chars().next().ok_or_else(|| anyhow!("股票代码为空"))?;
    match first {
        '6' | '5' => Ok(format!("sh{}", c)), // 6=沪市股票, 5=沪市基金/ETF (如 588090 科创板ETF)
        '0' | '3' | '1' => Ok(format!("sz{}", c)), // 0/3=深市股票, 1=深市基金/ETF
        _ => Err(anyhow!("无法识别股票代码 '{}'（只支持 6/5->sh, 0/3/1->sz）", c)),
    }
}

/// 解析腾讯日 K JSON：优先 data.{code}.qfqday，不存在则退回 data.{code}.day
fn parse_day_json(text: &str, code: &str) -> Result<Vec<Bar>> {
    let v: Value = serde_json::from_str(text).context("日K JSON 解析失败")?;
    let node = v
        .get("data")
        .and_then(|d| d.get(code))
        .ok_or_else(|| anyhow!("响应中缺少 data.{}", code))?;

    let arr = node
        .get("qfqday")
        .or_else(|| node.get("day"))
        .and_then(|a| a.as_array())
        .ok_or_else(|| anyhow!("data.{} 下既无 qfqday 也无 day 数组", code))?;

    let mut bars = Vec::with_capacity(arr.len());
    for row in arr {
        let Some(r) = row.as_array() else { continue };
        if r.len() < 6 { continue; }
        let date = r[0].as_str().unwrap_or("").to_string();
        if date.is_empty() { continue; }
        let p = |i: usize| -> f64 {
            r.get(i)
                .and_then(|x| x.as_str())
                .and_then(|s| s.parse::<f64>().ok())
                .or_else(|| r.get(i).and_then(|x| x.as_f64()))
                .unwrap_or(0.0)
        };
        bars.push(Bar {
            date,
            open: p(1),
            close: p(2),
            high: p(3),
            low: p(4),
            volume: p(5),
        });
    }
    Ok(bars)
}

/// 抓取前复权日 K。code 形如 sz300278 / sh600127（也可传裸代码，会自动 map_code）
pub fn fetch_qfq_day(code: &str, count: usize) -> Result<Vec<Bar>> {
    let full = map_code(code)?;
    // 主源新浪, 备源腾讯 (WAF 互备)。任一成功即用; 都失败才报。
    let sina = fetch_sina_day(&full, count);
    let tencent = (|| -> Result<Vec<Bar>> {
        let url = format!(
            "https://web.ifzq.gtimg.cn/appstock/app/fqkline/get?param={},day,,,{},qfq",
            full, count
        );
        let text = http_get(&url)?;
        Ok(parse_day_json(&text, &full)
            .with_context(|| format!("解析 {} 腾讯日K失败，接口返回: {}", full, &text[..text.len().min(300)]))?)
    })();
    match (sina, tencent) {
        (Ok(mut b), _) => {
            b.sort_by(|a, c| a.date.cmp(&c.date)); // 升序, 与下游一致
            Ok(b)
        }
        (Err(_), Ok(mut b)) => {
            b.sort_by(|a, c| a.date.cmp(&c.date));
            Ok(b)
        }
        (Err(e1), Err(e2)) => bail!("{} 日K 双源都失败: 新浪={} | 腾讯={}", full, e1, e2),
    }
}

/// 指数行情（复用同一解析逻辑），如 "sh000001"
pub fn fetch_index_daily(code: &str, count: usize) -> Result<Vec<Bar>> {
    fetch_qfq_day(code, count)
}

/// 实时快照：(最新价, 日期时间, 涨跌幅%)
/// 接口 https://qt.gtimg.cn/q={code} 返回 GBK 文本：
///   v_sz300278="51~名称~代码~当前价~昨收~...~索引30=时间戳~涨跌额~涨跌幅~..."
pub fn fetch_spot(code: &str) -> Option<(String, String, f64)> {
    let full = map_code(code).ok()?;
    let url = format!("https://qt.gtimg.cn/q={}", full);
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent("Mozilla/5.0 stock-forecast/0.1")
        .build()
        .ok()?;
    let resp = client.get(url).send().ok()?;
    if !resp.status().is_success() { return None; }
    let bytes = resp.bytes().ok()?;

    // GBK -> UTF-8（encoding_rs）；若解出乱码风险，至少不 panic
    let (text, _, _) = encoding_rs::GBK.decode(&bytes);

    let start = text.find('"')? + 1;
    let end = text[start..].find('"')? + start;
    let payload = &text[start..end];
    let f: Vec<&str> = payload.split('~').collect();

    let price = f.get(3)?.trim().to_string();
    let ts = f.get(30)?.trim().to_string();
    // 索引 31 = 涨跌额，索引 32 = 涨跌幅(%)
    let chg_pct = f.get(32).and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0);
    if price.is_empty() { return None; }
    Some((price, ts, chg_pct))
}

/// 用腾讯实时快照合成"当日K线"。
/// 背景：新浪/腾讯日K接口在盘中到收盘后数小时内不含当天这根K线，
/// 导致页面时间线总停在昨天。用快照补一根：3=现价 5=今开 6=成交量(手) 30=时间戳 33=最高 34=最低。
pub fn fetch_spot_bar(code: &str) -> Option<Bar> {
    let full = map_code(code).ok()?;
    let url = format!("https://qt.gtimg.cn/q={}", full);
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent("Mozilla/5.0 stock-forecast/0.1")
        .build()
        .ok()?;
    let resp = client.get(url).send().ok()?;
    if !resp.status().is_success() { return None; }
    let bytes = resp.bytes().ok()?;
    let (text, _, _) = encoding_rs::GBK.decode(&bytes);

    let start = text.find('"')? + 1;
    let end = text[start..].find('"')? + start;
    let f: Vec<&str> = text[start..end].split('~').collect();
    let num = |i: usize| f.get(i).and_then(|s| s.trim().parse::<f64>().ok());

    let close = num(3)?;
    if close <= 0.0 { return None; }
    let ts = f.get(30)?.trim().to_string(); // 形如 20261217150000
    if ts.len() < 8 { return None; }
    let date = format!("{}-{}-{}", &ts[0..4], &ts[4..6], &ts[6..8]);
    Some(Bar {
        date,
        open: num(5).filter(|v| *v > 0.0).unwrap_or(close),
        close,
        high: num(33).filter(|v| *v > 0.0).unwrap_or(close),
        low: num(34).filter(|v| *v > 0.0).unwrap_or(close),
        volume: num(6).map(|v| v * 100.0).unwrap_or(0.0), // 手 -> 股，与日K口径一致
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_mapping() {
        assert_eq!(map_code("300278").unwrap(), "sz300278");
        assert_eq!(map_code("600127").unwrap(), "sh600127");
        assert_eq!(map_code("603986").unwrap(), "sh603986");
        assert_eq!(map_code("300715").unwrap(), "sz300715");
        assert_eq!(map_code("300502").unwrap(), "sz300502");
        assert_eq!(map_code("sh000001").unwrap(), "sh000001");
        assert!(map_code("abc").is_err());
    }
}
