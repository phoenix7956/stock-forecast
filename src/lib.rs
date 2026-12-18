//! stock-forecast 库: 供 CLI (main.rs) 复用数据/模型层。
//!
//! Web 用的「持仓全量预测」聚合 + 缓存在 forecast.rs (lib 与 bin server 共用一份)。

pub mod backtest;
pub mod calendar;
pub mod cli;
pub mod data;
pub mod forecast;
pub mod model;
pub mod report;
