//! 内置 HTTP 看板（仅 std::net，无额外依赖）：GET /、/api/status、/api/backtest、/api/screen

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use qcore::{format_date, parse_date, Date, FeeConfig};
use qdata::Store;
use qengine::{run, BacktestConfig, BoardFilter, MarketData, SelectParams, StrategyKind};

use crate::{analyze_benchmark, json_escape, num, result_json};

pub fn serve(root: String, port: u16) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|e| anyhow!("无法监听 127.0.0.1:{port}: {e}"))?;
    println!("RustQuant 看板已启动: http://127.0.0.1:{port}/");
    println!("数据根目录: {root}");
    let root = Arc::new(root);
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let root = Arc::clone(&root);
                std::thread::spawn(move || {
                    let _ = handle(stream, &root);
                });
            }
            Err(e) => eprintln!("accept 失败: {e}"),
        }
    }
    Ok(())
}

fn handle(mut stream: TcpStream, root: &str) -> Result<()> {
    let mut buf = [0u8; 16384];
    let n = stream.read(&mut buf)?;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]).to_string();
    let first = req.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    if method != "GET" {
        return respond(&mut stream, 405, "text/plain; charset=utf-8", "method not allowed");
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, parse_query(q)),
        None => (target, HashMap::new()),
    };
    match path {
        "/" => respond(&mut stream, 200, "text/html; charset=utf-8", INDEX_HTML),
        "/api/status" => respond_json(&mut stream, api_status(root)),
        "/api/backtest" => respond_json(&mut stream, api_backtest(root, &query)),
        "/api/screen" => respond_json(&mut stream, api_screen(root, &query)),
        _ => respond(&mut stream, 404, "text/plain; charset=utf-8", "not found"),
    }
}

fn respond_json(stream: &mut TcpStream, r: Result<String>) -> Result<()> {
    match r {
        Ok(j) => respond(stream, 200, "application/json; charset=utf-8", &j),
        Err(e) => {
            let body = format!(
                "{{\"ok\":false,\"error\":\"{}\"}}",
                json_escape(&format!("{e:#}"))
            );
            respond(stream, 500, "application/json; charset=utf-8", &body)
        }
    }
}

fn respond(stream: &mut TcpStream, status: u16, ctype: &str, body: &str) -> Result<()> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        body.as_bytes().len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn qs(q: &HashMap<String, String>, key: &str, default: &str) -> String {
    q.get(key).cloned().unwrap_or_else(|| default.to_string())
}

fn qf(q: &HashMap<String, String>, key: &str, default: f64) -> f64 {
    q.get(key)
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(default)
}

fn qu(q: &HashMap<String, String>, key: &str, default: usize) -> usize {
    q.get(key).and_then(|v| v.parse::<usize>().ok()).unwrap_or(default)
}

fn latest_date(root: &str) -> Option<Date> {
    let store = Store::new(root);
    store
        .read_index_daily("000300.SH")
        .ok()
        .and_then(|v| v.last().map(|b| b.date))
}

fn api_status(root: &str) -> Result<String> {
    let store = Store::new(root);
    let ver = store.manifest_version().unwrap_or_else(|_| "unknown".to_string());
    let years = store.daily_years();
    let cal = store.read_calendar().unwrap_or_default();
    let first = cal.first().copied().unwrap_or(0);
    let last = latest_date(root).unwrap_or_else(|| cal.last().copied().unwrap_or(0));
    let years_json = years
        .iter()
        .map(|y| y.to_string())
        .collect::<Vec<_>>()
        .join(",");
    Ok(format!(
        "{{\"ok\":true,\"data_root\":\"{}\",\"manifest_version\":\"{}\",\"years\":[{}],\"first_date\":\"{}\",\"last_date\":\"{}\"}}",
        json_escape(root),
        json_escape(&ver),
        years_json,
        format_date(first),
        format_date(last)
    ))
}

fn api_backtest(root: &str, q: &HashMap<String, String>) -> Result<String> {
    let strategy_name = qs(q, "strategy", "lowvol");
    let lookback = qu(q, "lookback", 250);
    let strategy = StrategyKind::parse(&strategy_name, lookback)
        .ok_or_else(|| anyhow!("未知策略: {strategy_name}"))?;
    let top_k = qu(q, "top", 10).max(1);
    let rebalance_days = qu(q, "rebalance", 10).max(1);
    let start = parse_date(&qs(q, "start", "2021-01-01"))
        .ok_or_else(|| anyhow!("start 日期格式应为 YYYY-MM-DD"))?;
    let end_default = latest_date(root).unwrap_or_else(|| parse_date("2026-12-24").unwrap());
    let end = parse_date(&qs(q, "end", &format_date(end_default))).unwrap_or(end_default);
    if end < start {
        return Err(anyhow!("end 早于 start"));
    }
    let cash = qf(q, "cash", 1_000_000.0).max(1000.0);
    let min_amount = qf(q, "min_amount", 50_000_000.0);
    let board = BoardFilter::parse(&qs(q, "board", "main"));
    let mf_str = qs(q, "market_filter", "");
    let mf = if mf_str.is_empty() {
        None
    } else {
        let mut it = mf_str.split(':');
        let code = it
            .next()
            .filter(|c| !c.is_empty())
            .unwrap_or("000300.SH")
            .to_string();
        let win = it.next().and_then(|x| x.parse::<usize>().ok()).unwrap_or(20);
        Some((code, win))
    };
    let mut index_codes = vec!["000300.SH".to_string()];
    if let Some((c, _)) = &mf {
        if !index_codes.contains(c) {
            index_codes.push(c.clone());
        }
    }
    let store = Store::new(root);
    let (md, info) = MarketData::load_with_info(&store, start - 400, end, &index_codes)?;
    eprintln!("[server] 行情来源 {}，用时 {:.2}s", info.source, info.secs);
    let cfg = BacktestConfig {
        start,
        end,
        initial_cash: cash,
        rebalance_days,
        select: SelectParams {
            top_k,
            board,
            min_amount,
            min_list_days: 120,
            exclude_st: true,
        },
        fee: FeeConfig::default(),
        market_filter: mf,
        exposure: None,
    };
    let res = run(&md, &strategy, &cfg);
    let bench = analyze_benchmark(&md, &res);
    Ok(result_json(&res, &cfg, &strategy_name, lookback, &bench))
}

fn api_screen(root: &str, q: &HashMap<String, String>) -> Result<String> {
    let strategy_name = qs(q, "strategy", "lowvol");
    let lookback = qu(q, "lookback", 250);
    let strategy = StrategyKind::parse(&strategy_name, lookback)
        .ok_or_else(|| anyhow!("未知策略: {strategy_name}"))?;
    let top_k = qu(q, "top", 10).max(1);
    let date = match parse_date(&qs(q, "date", "")) {
        Some(d) => d,
        None => latest_date(root).ok_or_else(|| anyhow!("无法确定最新交易日"))?,
    };
    let start = date - 500;
    let store = Store::new(root);
    let (md, info) = MarketData::load_with_info(&store, start, date, &[])?;
    eprintln!("[server] 行情来源 {}，用时 {:.2}s", info.source, info.secs);
    let sp = SelectParams {
        top_k,
        board: BoardFilter::parse(&qs(q, "board", "main")),
        min_amount: qf(q, "min_amount", 50_000_000.0),
        min_list_days: 120,
        exclude_st: true,
    };
    let targets = strategy.select(&md, date, &sp);
    let mut items = Vec::new();
    for (id, w) in &targets {
        let sym = &md.symbols[*id as usize];
        let s = md.series[*id as usize].as_ref();
        let close = s.and_then(|s| s.close_at(date)).unwrap_or(f64::NAN);
        let amt = s.and_then(|s| s.avg_amount(date, 20)).unwrap_or(f64::NAN);
        let mv = md.mv.get(&(*id, date)).copied().unwrap_or(f64::NAN);
        items.push(format!(
            "{{\"symbol\":\"{}\",\"weight\":{},\"close\":{},\"amt20\":{},\"mv\":{}}}",
            json_escape(sym),
            num(*w),
            num(close),
            num(amt),
            num(mv)
        ));
    }
    Ok(format!(
        "{{\"ok\":true,\"date\":\"{}\",\"items\":[{}]}}",
        format_date(date),
        items.join(",")
    ))
}

const INDEX_HTML: &str = r##"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>RustQuant · A股量化平台</title>
<style>
:root{--bg:#0b1220;--panel:#121c30;--line:#22314d;--text:#e6edf7;--muted:#8fa3c0;--accent:#4f9cff;--good:#2ecc8f;--bad:#ff6b6b}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--text);font:14px/1.5 -apple-system,"Segoe UI","Microsoft YaHei",sans-serif}
header{display:flex;justify-content:space-between;align-items:center;padding:14px 22px;border-bottom:1px solid var(--line)}
header h1{margin:0;font-size:18px}
header h1 span{font-size:12px;color:var(--muted);font-weight:400;margin-left:8px}
#status{color:var(--muted);font-size:12px}
main{padding:18px 22px;display:grid;gap:16px;max-width:1280px;margin:0 auto}
.panel{background:var(--panel);border:1px solid var(--line);border-radius:10px;padding:16px}
.panel h2{margin:0 0 12px;font-size:15px}
form{display:grid;grid-template-columns:repeat(auto-fill,minmax(170px,1fr));gap:10px 14px;align-items:end}
label{display:flex;flex-direction:column;gap:4px;font-size:12px;color:var(--muted)}
input,select{background:#0e1729;color:var(--text);border:1px solid var(--line);border-radius:6px;padding:6px 8px;font-size:13px}
button{grid-column:1/-1;background:var(--accent);color:#fff;border:0;border-radius:6px;padding:9px 14px;font-size:14px;cursor:pointer}
button:hover{filter:brightness(1.1)}
.cards{display:grid;grid-template-columns:repeat(auto-fill,minmax(130px,1fr));gap:10px;margin-bottom:14px}
.card{background:#0e1729;border:1px solid var(--line);border-radius:8px;padding:10px}
.card .k{font-size:11px;color:var(--muted)}
.card .v{font-size:18px;font-weight:600;margin-top:2px}
canvas{width:100%;height:300px;background:#0e1729;border:1px solid var(--line);border-radius:8px;display:block}
table{width:100%;border-collapse:collapse;font-size:12px;margin-top:12px}
th,td{padding:6px 8px;border-bottom:1px solid var(--line);text-align:right}
th:first-child,td:first-child,th:nth-child(2),td:nth-child(2){text-align:left}
th{color:var(--muted);font-weight:500}
.err{color:var(--bad)}.good{color:var(--good)}.bad{color:var(--bad)}
.muted{color:var(--muted);font-size:12px;font-weight:400}
</style></head>
<body>
<header><h1>RustQuant <span>A 股量化研究平台 · 数据源 quant_data_v2</span></h1><div id="status">加载中…</div></header>
<main>
<section class="panel">
<h2>策略回测</h2>
<form id="f">
<label>策略<select name="strategy"><option value="momentum">动量 Momentum</option><option value="reversal">反转 Reversal</option><option value="lowvol">低波动 LowVol</option><option value="microcap">微盘 Microcap</option></select></label>
<label>回看天数<input name="lookback" type="number" value="60" min="1"></label>
<label>持仓数<input name="top" type="number" value="10" min="1"></label>
<label>调仓间隔(交易日)<input name="rebalance" type="number" value="5" min="1"></label>
<label>开始日期<input name="start" value="2021-01-01"></label>
<label>结束日期<input name="end" value=""></label>
<label>初始资金(元)<input name="cash" type="number" value="1000000" step="10000"></label>
<label>最小20日均额(万元)<input name="min_amount" type="number" value="5000"></label>
<label>板块<select name="board"><option value="main">沪深主板</option><option value="all">全部</option></select></label>
<label>指数择时<select name="market_filter"><option value="">关闭</option><option value="000300.SH:20">沪深300 收盘≥MA20</option><option value="000300.SH:60">沪深300 收盘≥MA60</option></select></label>
<button type="submit">运行回测</button>
</form>
</section>
<section class="panel" id="result"><h2>结果</h2><p class="muted">填写参数后点击「运行回测」。行情优先读取本地快照，其次 DuckDB 只读库；实际来源与耗时见服务端日志。</p></section>
</main>
<script>
const $=s=>document.querySelector(s);
const fx=(x,d=2)=>x==null?'—':Number(x).toFixed(d);
const fmtPct=x=>x==null?'—':(Number(x)*100).toFixed(2)+'%';
const fmtNum=(x,d=2)=>x==null?'—':Number(x).toLocaleString('zh-CN',{minimumFractionDigits:d,maximumFractionDigits:d});
fetch('/api/status').then(r=>r.json()).then(j=>{
  if(!j.ok){$('#status').textContent='状态读取失败';return;}
  $('#status').textContent='数据 '+j.manifest_version+' · '+j.first_date+' ~ '+j.last_date+' · 年份 '+j.years.join(',');
  const endInput=$('#f [name=end]'); if(!endInput.value) endInput.value=j.last_date;
}).catch(e=>{$('#status').textContent='状态读取失败: '+e;});
$('#f').addEventListener('submit',async ev=>{
  ev.preventDefault();
  const fd=new FormData(ev.target);
  const p=new URLSearchParams();
  for(const [k,v] of fd.entries()){ if(v!=='') p.set(k,v); }
  p.set('min_amount',String(Number(fd.get('min_amount'))*10000));
  $('#result').innerHTML='<h2>结果</h2><p class="muted">回测运行中，请稍候…</p>';
  const t0=performance.now();
  try{
    const r=await fetch('/api/backtest?'+p.toString());
    const j=await r.json();
    if(!j.ok) throw new Error(j.error||'未知错误');
    render(j,((performance.now()-t0)/1000).toFixed(1));
  }catch(e){ $('#result').innerHTML='<h2>结果</h2><p class="err">回测失败: '+e.message+'</p>'; }
});
function render(j,secs){
  const m=j.metrics;
  const cards=[
    ['总收益',fmtPct(m.total_return),m.total_return>=0?'good':'bad'],
    ['年化 CAGR',fmtPct(m.cagr),m.cagr>=0?'good':'bad'],
    ['年化波动',fmtPct(m.ann_vol),''],
    ['Sharpe',fx(m.sharpe),''],
    ['最大回撤',fmtPct(m.max_drawdown),'bad'],
    ['Calmar',fx(m.calmar),''],
    ['期末权益',fmtNum(m.final_equity,0),''],
    ['成交笔数',String(m.n_trades),''],
    ['总费用',fmtNum(m.total_fees,2),''],
    ['换手倍数',fx(m.turnover)+'x',''],
  ];
  let html='<h2>回测结果 <span class="muted">'+j.strategy+(j.lookback?' · lookback '+j.lookback:'')+' · '+j.start+' ~ '+j.end+' · '+secs+'s</span></h2><div class="cards">';
  for(const [k,v,cls] of cards) html+='<div class="card"><div class="k">'+k+'</div><div class="v '+cls+'">'+v+'</div></div>';
  html+='</div><canvas id="chart" height="300"></canvas>';
  html+='<table><thead><tr><th>日期</th><th>标的</th><th>方向</th><th>数量</th><th>价格</th><th>金额</th><th>费用</th></tr></thead><tbody>';
  const tr=j.trades.slice(-200).reverse();
  for(const t of tr) html+='<tr><td>'+t.date+'</td><td>'+t.symbol+'</td><td class="'+(t.side==='BUY'?'good':'bad')+'">'+(t.side==='BUY'?'买入':'卖出')+'</td><td>'+t.qty+'</td><td>'+Number(t.price).toFixed(2)+'</td><td>'+fmtNum(t.amount,0)+'</td><td>'+fmtNum(t.fee,2)+'</td></tr>';
  html+='</tbody></table>';
  $('#result').innerHTML=html;
  drawChart(j.equity);
}
function drawChart(eq){
  const c=document.getElementById('chart');
  if(!c||!eq||eq.length===0) return;
  const dpr=window.devicePixelRatio||1;
  const w=c.clientWidth||960,h=300;
  c.width=w*dpr;c.height=h*dpr;
  const g=c.getContext('2d');g.scale(dpr,dpr);
  let lo=Infinity,hi=-Infinity;
  for(const v of eq){if(v<lo)lo=v;if(v>hi)hi=v;}
  const pad=20;
  const x=i=>pad+(w-2*pad)*i/Math.max(1,eq.length-1);
  const y=v=>h-pad-(h-2*pad)*(v-lo)/Math.max(1e-9,hi-lo);
  g.strokeStyle='#22314d';g.lineWidth=1;
  for(let k=0;k<=4;k++){const yy=pad+(h-2*pad)*k/4;g.beginPath();g.moveTo(pad,yy);g.lineTo(w-pad,yy);g.stroke();}
  g.strokeStyle='#4f9cff';g.lineWidth=1.6;g.beginPath();
  for(let i=0;i<eq.length;i++){const xx=x(i),yy=y(eq[i]);if(i===0)g.moveTo(xx,yy);else g.lineTo(xx,yy);}
  g.stroke();
  g.fillStyle='#8fa3c0';g.font='11px sans-serif';
  g.fillText('最高 '+fmtNum(hi,0),pad,12);
  g.fillText('最低 '+fmtNum(lo,0),pad,h-6);
}
</script>
</body></html>
"##;
