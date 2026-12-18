# stock-forecast

基于蒙特卡洛 + 技术指标 + 恐慌择时信号的 A 股本地预测工具。

它读取 `holdings.csv` 中的持仓代码，调用公开的 A 股行情接口拉取历史 K 线与实时快照，
在本地完成 OU/GARCH/ATR 等计算，输出 Markdown/CSV 预测明细，也可以启动本地 Web 页面
查看 10 日走势曲线与持仓编辑器。

## 安装

需要 Rust 工具链与可访问外网的环境（行情接口默认使用新浪 / 腾讯公开行情源）。

```bash
cargo build --release
```

也可以直接使用脚本：

```bash
./run.sh
./run.sh server --port 8090
```

## 持仓文件

`holdings.csv` 是本地个人持仓文件，默认不应提交到版本库。仓库提供
`holdings.example.csv` 作为模板：

```csv
code,name,cost,qty
000001,示例股票,10.00,100
510300,示例ETF,3.80,500
```

将示例复制为 `holdings.csv` 后，按真实需要填写。真实文件包含成本、数量、
盈亏等信息，建议始终保持本地私有。

## 运行

CLI：

```bash
./run.sh --days=10 --mc=20000
```

Web：

```bash
./run.sh server --port 8090
```

浏览器访问 `http://127.0.0.1:8090`。Web 服务默认只绑定本机回环地址。

## 外部网络请求

运行时会请求以下公开行情/数据源：

- 新浪 K 线接口：`https://quotes.sina.cn/...`
- 腾讯前复权 K 线：`https://web.ifzq.gtimg.cn/...`
- 腾讯实时快照：`https://qt.gtimg.cn/...`
- 网页图表库 ECharts 5.5.1：`https://cdn.jsdelivr.net/npm/echarts@5.5.1/dist/echarts.min.js`

开源许可证只授予本仓库代码的许可，不代表授予第三方行情数据、CDN 资源或
ECharts 的再分发权。行情数据来自新浪 / 腾讯公开接口，具体可再分发范围
以对应数据服务条款为准；本项目不保证这些接口的持续可用性、数据所有权
或第三方权利。ECharts 为 MIT License，当前网页固定加载 `5.5.1`；再分发
ECharts 时请遵循其许可证与署名要求。

## 第三方组件
- ECharts 5.5.1：MIT License，通过 `web/index.html` 从 jsDelivr 加载。
- Rust 依赖：见 `Cargo.lock`，许可证由各自上游决定。

## 免责声明
本工具用于技术研究与个人学习，不是投资建议。使用本项目、调用行情接口、
基于本项目做出的任何交易决策及其后果，均由使用者自行承担。
