//! 内存行情：按标的存日线序列，另含涨跌停、ST、市值、复权因子、指数。

use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use qcore::{Date, Limit};
use qdata::Store;

#[derive(Clone, Debug, Default)]
pub struct Series {
    pub dates: Vec<Date>,
    pub open: Vec<f64>,
    pub high: Vec<f64>,
    pub low: Vec<f64>,
    pub close: Vec<f64>,
    pub volume: Vec<f64>,
    pub amount: Vec<f64>,
    /// 前复权开盘价/收盘价（= 原始价 × 当日因子 / 最新因子），用于撮合与净值。
    pub adj_open: Vec<f64>,
    pub adj_close: Vec<f64>,
}

impl Series {
    pub fn len(&self) -> usize {
        self.dates.len()
    }
    pub fn is_empty(&self) -> bool {
        self.dates.is_empty()
    }
    pub fn idx_at(&self, date: Date) -> Option<usize> {
        self.dates.binary_search(&date).ok()
    }
    pub fn close_at(&self, date: Date) -> Option<f64> {
        self.idx_at(date).map(|i| self.close[i])
    }
    pub fn open_at(&self, date: Date) -> Option<f64> {
        self.idx_at(date).map(|i| self.open[i])
    }
    pub fn adj_open_at(&self, date: Date) -> Option<f64> {
        self.idx_at(date)
            .and_then(|i| self.adj_open.get(i).copied())
            .or_else(|| self.open_at(date))
    }
    pub fn adj_close_at(&self, date: Date) -> Option<f64> {
        self.idx_at(date)
            .and_then(|i| self.adj_close.get(i).copied())
            .or_else(|| self.close_at(date))
    }
    /// 截至 date（含）最近 n 根 bar 的平均成交额（元）。
    pub fn avg_amount(&self, date: Date, n: usize) -> Option<f64> {
        if n == 0 {
            return None;
        }
        let i = self.idx_at(date)?;
        if i + 1 < n {
            return None;
        }
        let s: f64 = self.amount[i + 1 - n..=i].iter().sum();
        Some(s / n as f64)
    }
    /// n 个交易日收益率（不复权，用于展示/简单因子）。
    pub fn ret(&self, date: Date, lookback: usize) -> Option<f64> {
        if lookback == 0 {
            return None;
        }
        let i = self.idx_at(date)?;
        if i < lookback {
            return None;
        }
        let a = self.close[i - lookback];
        if a > 0.0 {
            Some(self.close[i] / a - 1.0)
        } else {
            None
        }
    }
    /// 过去 lookback 日收益率标准差（样本）。
    pub fn vol(&self, date: Date, lookback: usize) -> Option<f64> {
        if lookback < 2 {
            return None;
        }
        let i = self.idx_at(date)?;
        if i < lookback {
            return None;
        }
        let mut rets = Vec::with_capacity(lookback);
        for k in (i + 1 - lookback)..=i {
            let a = self.close[k - 1];
            if a > 0.0 {
                rets.push(self.close[k] / a - 1.0);
            }
        }
        if rets.len() < 2 {
            return None;
        }
        let mean = rets.iter().sum::<f64>() / rets.len() as f64;
        let var = rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (rets.len() - 1) as f64;
        Some(var.sqrt())
    }
}

/// 按日期升序重排单个标的的全部列（仅在库内行序非有序时调用）。
fn sort_series_by_date(s: &mut Series) {
    let n = s.dates.len();
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by_key(|&i| s.dates[i]);
    let dates: Vec<Date> = idx.iter().map(|&i| s.dates[i]).collect();
    let pick = |v: &[f64]| -> Vec<f64> { idx.iter().map(|&i| v[i]).collect() };
    let open = pick(&s.open);
    let high = pick(&s.high);
    let low = pick(&s.low);
    let close = pick(&s.close);
    let volume = pick(&s.volume);
    let amount = pick(&s.amount);
    s.dates = dates;
    s.open = open;
    s.high = high;
    s.low = low;
    s.close = close;
    s.volume = volume;
    s.amount = amount;
}

pub struct MarketData {
    pub symbols: Vec<String>,
    pub symbol_id: HashMap<String, u32>,
    pub series: Vec<Option<Series>>,
    /// 每个交易日有 bar 的标的列表。
    pub day_symbols: BTreeMap<Date, Vec<u32>>,
    pub limits: HashMap<(u32, Date), Limit>,
    pub st: HashMap<u32, Vec<(Date, Date)>>,
    pub mv: HashMap<(u32, Date), f64>,
    pub list_dates: HashMap<u32, Date>,
    pub adj: HashMap<u32, Vec<(Date, f64)>>,
    pub index: HashMap<String, Vec<(Date, f64)>>,
}

impl MarketData {
    /// 统一入口：优先使用本地 DuckDB 列式缓存（自动增量同步），
    /// 不可用（未建库 / 被占用 / 出错）时回退到 Parquet 直读。
    /// 设置环境变量 `RUSTQUANT_NO_DB=1` 可强制走 Parquet。
    pub fn load(
        store: &Store,
        start: Date,
        end: Date,
        index_codes: &[String],
    ) -> Result<MarketData> {
        if std::env::var("RUSTQUANT_NO_DB").ok().as_deref() == Some("1") {
            return Self::load_parquet(store, start, end, index_codes);
        }
        let path = qdata::db::default_db_path();
        match Self::load_from_db_path(store, &path, start, end, index_codes) {
            Ok(md) => Ok(md),
            Err(e) => {
                eprintln!("[qdata] DuckDB 缓存不可用，回退 Parquet 直读: {e:#}");
                Self::load_parquet(store, start, end, index_codes)
            }
        }
    }

    /// 只从 DuckDB 数据库载入（自动增量同步），**不回落** Parquet 直读。
    /// 供滚动验证等引擎任务使用：数据必须来自数据库/快照，数据库不可用时直接报错。
    /// 忽略 `RUSTQUANT_NO_DB`（不会因此切到慢速 Parquet 路径）。
    pub fn load_from_db_only(
        store: &Store,
        start: Date,
        end: Date,
        index_codes: &[String],
    ) -> Result<MarketData> {
        let path = qdata::db::default_db_path();
        Self::load_from_db_path(store, &path, start, end, index_codes)
    }

    /// 打开（必要时增量同步）指定路径的 DuckDB 库并从库中载入行情。
    pub fn load_from_db_path(
        store: &Store,
        db_path: &std::path::Path,
        start: Date,
        end: Date,
        index_codes: &[String],
    ) -> Result<MarketData> {
        let db = qdata::db::Db::open_synced(store, db_path)?;
        Self::load_from_db(&db, start, end, index_codes)
    }

    /// 从已同步的 DuckDB 库载入行情（语义与 `load_parquet` 一致）。
    pub fn load_from_db(
        db: &qdata::db::Db,
        start: Date,
        end: Date,
        index_codes: &[String],
    ) -> Result<MarketData> {
        use qdata::db::to_limit;

        let mut md = MarketData {
            symbols: Vec::new(),
            symbol_id: HashMap::new(),
            series: Vec::new(),
            day_symbols: BTreeMap::new(),
            limits: HashMap::new(),
            st: HashMap::new(),
            mv: HashMap::new(),
            list_dates: HashMap::new(),
            adj: HashMap::new(),
            index: HashMap::new(),
        };

        // 0) 符号表（sym id → 名称 / 上市退市）
        let syms = db.symbols_with_master()?;
        let mut name_of: HashMap<i32, &str> = HashMap::with_capacity(syms.len());
        for s in &syms {
            name_of.insert(s.sym, s.symbol.as_str());
        }

        // 1) 日线（库内按 date, sym 存储：单遍直接构建各标的序列，省去中间元组缓冲）
        let daily = db.daily_range(start, end)?;
        let n = daily.date.len();
        let max_sym = daily.sym.iter().copied().max().unwrap_or(0);
        let mut db2local: Vec<u32> = if max_sym > 0 {
            vec![u32::MAX; max_sym as usize + 1]
        } else {
            Vec::new()
        };
        let mut series: Vec<Series> = Vec::new();
        let mut unsorted: Vec<bool> = Vec::new();
        let mut last_date: Vec<Date> = Vec::new();
        for i in 0..n {
            let dsym = daily.sym[i];
            let mut id = if dsym >= 0 && (dsym as usize) < db2local.len() {
                db2local[dsym as usize]
            } else {
                u32::MAX
            };
            if id == u32::MAX {
                id = series.len() as u32;
                let name = name_of.get(&dsym).map(|s| s.to_string()).unwrap_or_default();
                md.symbols.push(name.clone());
                md.symbol_id.insert(name, id);
                if dsym >= 0 && (dsym as usize) < db2local.len() {
                    db2local[dsym as usize] = id;
                }
                series.push(Series::default());
                unsorted.push(false);
                last_date.push(i32::MIN);
            }
            let k = id as usize;
            let d = daily.date[i];
            if d < last_date[k] {
                unsorted[k] = true;
            }
            last_date[k] = d;
            let s = &mut series[k];
            s.dates.push(d);
            s.open.push(daily.open[i]);
            s.high.push(daily.high[i]);
            s.low.push(daily.low[i]);
            s.close.push(daily.close[i]);
            s.volume.push(daily.volume[i]);
            s.amount.push(daily.amount[i]);
        }
        for (k, s) in series.iter_mut().enumerate() {
            if unsorted[k] {
                sort_series_by_date(s);
            }
        }
        md.series = series.into_iter().map(Some).collect();
        for (id, ser) in md.series.iter().enumerate() {
            if let Some(s) = ser {
                for &d in &s.dates {
                    md.day_symbols.entry(d).or_default().push(id as u32);
                }
            }
        }

        let local_of = |dsym: i32| -> Option<u32> {
            if dsym >= 0 && (dsym as usize) < db2local.len() {
                let id = db2local[dsym as usize];
                if id != u32::MAX {
                    return Some(id);
                }
            }
            None
        };

        // 2) 涨跌停价
        let lim = db.limits_range(start, end)?;
        md.limits.reserve(lim.sym.len());
        for i in 0..lim.sym.len() {
            if let Some(id) = local_of(lim.sym[i]) {
                md.limits
                    .insert((id, lim.date[i]), to_limit(lim.up[i], lim.down[i]));
            }
        }

        // 3) ST 区间
        for (dsym, s, e) in db.st_all()? {
            if let Some(id) = local_of(dsym) {
                md.st.entry(id).or_default().push((s, e));
            }
        }
        for v in md.st.values_mut() {
            v.sort_by_key(|x| x.0);
        }

        // 4) 每日总市值
        let mv = db.mv_range(start, end)?;
        md.mv.reserve(mv.sym.len());
        for i in 0..mv.sym.len() {
            if let Some(id) = local_of(mv.sym[i]) {
                if mv.mv[i].is_finite() {
                    md.mv.insert((id, mv.date[i]), mv.mv[i]);
                }
            }
        }

        // 5) 上市日期
        for s in &syms {
            if let Some(id) = local_of(s.sym) {
                if let Some(ld) = s.list_date {
                    md.list_dates.insert(id, ld);
                }
            }
        }

        // 6) 复权因子（事件表，截至 end）
        let adj = db.adj_upto(end)?;
        for i in 0..adj.sym.len() {
            if let Some(id) = local_of(adj.sym[i]) {
                md.adj
                    .entry(id)
                    .or_default()
                    .push((adj.date[i], adj.factor[i]));
            }
        }
        for v in md.adj.values_mut() {
            v.sort_by_key(|x| x.0);
        }

        // 6.5) 前复权价
        md.fill_adj_prices();

        // 7) 指数日线（截至 end 的全量历史，与 Parquet 路径一致）
        for code in index_codes {
            let bars = db.index_upto(code, end)?;
            if bars.is_empty() {
                continue;
            }
            md.index.insert(code.clone(), bars);
        }

        Ok(md)
    }

    fn fill_adj_prices(&mut self) {
        // 前复权价：k = factor(date) / factor(最后一根 bar)
        let mut adj_px: Vec<Option<(Vec<f64>, Vec<f64>)>> = Vec::with_capacity(self.series.len());
        for (id, ser) in self.series.iter().enumerate() {
            let Some(s) = ser else {
                adj_px.push(None);
                continue;
            };
            let n = s.len();
            if n == 0 {
                adj_px.push(None);
                continue;
            }
            let last_f = self.factor_at(id as u32, s.dates[n - 1]);
            let mut ao = Vec::with_capacity(n);
            let mut ac = Vec::with_capacity(n);
            for i in 0..n {
                let f = self.factor_at(id as u32, s.dates[i]);
                let k = if last_f > 0.0 { f / last_f } else { 1.0 };
                ao.push(s.open[i] * k);
                ac.push(s.close[i] * k);
            }
            adj_px.push(Some((ao, ac)));
        }
        for (id, ser) in self.series.iter_mut().enumerate() {
            if let Some(s) = ser.as_mut() {
                if let Some((ao, ac)) = adj_px[id].take() {
                    s.adj_open = ao;
                    s.adj_close = ac;
                }
            }
        }
    }

    /// Parquet 直读路径（旧的加载方式，保留作对照与回退）。
    pub fn load_parquet(
        store: &Store,
        start: Date,
        end: Date,
        index_codes: &[String],
    ) -> Result<MarketData> {
        let mut md = MarketData {
            symbols: Vec::new(),
            symbol_id: HashMap::new(),
            series: Vec::new(),
            day_symbols: BTreeMap::new(),
            limits: HashMap::new(),
            st: HashMap::new(),
            mv: HashMap::new(),
            list_dates: HashMap::new(),
            adj: HashMap::new(),
            index: HashMap::new(),
        };

        let start_year = qcore::year_of(start);
        let end_year = qcore::year_of(end);

        // 1) 日线：按年读取，构建每标的序列
        let mut raw: Vec<Vec<(Date, f64, f64, f64, f64, f64, f64)>> = Vec::new();
        for year in start_year..=end_year {
            let file = format!("stock/1d/{year}.parquet");
            if !store.has(&file) {
                continue;
            }
            let dy = store.read_daily_columns_year(year)?;
            for i in 0..dy.len() {
                let d = dy.dates[i];
                if d < start || d > end {
                    continue;
                }
                let sym = &dy.symbols[i];
                let id = match md.symbol_id.get(sym) {
                    Some(id) => *id,
                    None => {
                        let id = md.symbols.len() as u32;
                        md.symbols.push(sym.clone());
                        md.symbol_id.insert(sym.clone(), id);
                        raw.push(Vec::new());
                        id
                    }
                };
                raw[id as usize].push((
                    d,
                    dy.open[i],
                    dy.high[i],
                    dy.low[i],
                    dy.close[i],
                    dy.volume[i],
                    dy.amount[i],
                ));
            }
        }
        md.series = vec![None; md.symbols.len()];
        for (id, mut rows) in raw.into_iter().enumerate() {
            rows.sort_by_key(|r| r.0);
            let mut s = Series::default();
            for (d, o, h, l, c, v, a) in rows {
                s.dates.push(d);
                s.open.push(o);
                s.high.push(h);
                s.low.push(l);
                s.close.push(c);
                s.volume.push(v);
                s.amount.push(a);
            }
            md.series[id] = Some(s);
        }
        for (id, ser) in md.series.iter().enumerate() {
            if let Some(s) = ser {
                for &d in &s.dates {
                    md.day_symbols.entry(d).or_default().push(id as u32);
                }
            }
        }

        // 2) 涨跌停价
        for year in start_year..=end_year {
            let file = format!("reference/price_limits/{year}.parquet");
            if !store.has(&file) {
                continue;
            }
            for (sym, d, lim) in store.read_price_limits_year(year)? {
                if let Some(id) = md.symbol_id.get(&sym) {
                    md.limits.insert((*id, d), lim);
                }
            }
        }

        // 3) ST 区间
        for (sym, s, e) in store.read_st_history()? {
            if let Some(id) = md.symbol_id.get(&sym) {
                md.st.entry(*id).or_default().push((s, e));
            }
        }
        for v in md.st.values_mut() {
            v.sort_by_key(|x| x.0);
        }

        // 4) 每日总市值
        for year in start_year..=end_year {
            let file = format!("reference/share_capital_daily/{year}.parquet");
            if !store.has(&file) {
                continue;
            }
            for (sym, d, mv) in store.read_total_mv_year(year)? {
                if let Some(id) = md.symbol_id.get(&sym) {
                    md.mv.insert((*id, d), mv);
                }
            }
        }

        // 5) 上市日期
        for info in store.read_securities_master()? {
            if let Some(id) = md.symbol_id.get(&info.symbol) {
                if let Some(ld) = info.list_date {
                    md.list_dates.insert(*id, ld);
                }
            }
        }

        // 6) 复权因子（2011 起全量，事件表，按 asof 取最近一次）
        for year in 2011..=end_year {
            let file = format!("stock/adj_factor/{year}.parquet");
            if !store.has(&file) {
                continue;
            }
            for (sym, d, f) in store.read_adj_factors_year(year)? {
                if let Some(id) = md.symbol_id.get(&sym) {
                    md.adj.entry(*id).or_default().push((d, f));
                }
            }
        }
        for v in md.adj.values_mut() {
            v.sort_by_key(|x| x.0);
        }

        // 6.5) 前复权价
        md.fill_adj_prices();

        // 7) 指数日线
        for code in index_codes {
            let file = format!("index/1d/{code}.parquet");
            if !store.has(&file) {
                continue;
            }
            let bars = store.read_index_daily(code)?;
            md.index
                .insert(code.clone(), bars.into_iter().map(|b| (b.date, b.close)).collect());
        }

        Ok(md)
    }

    pub fn id_of(&self, symbol: &str) -> Option<u32> {
        self.symbol_id.get(symbol).copied()
    }

    pub fn open_price(&self, symbol: &str, date: Date) -> Option<f64> {
        let id = self.id_of(symbol)?;
        let s = self.series.get(id as usize)?.as_ref()?;
        s.open_at(date)
    }

    /// 前复权开盘价（撮合价）。
    pub fn adj_open_price(&self, symbol: &str, date: Date) -> Option<f64> {
        let id = self.id_of(symbol)?;
        let s = self.series.get(id as usize)?.as_ref()?;
        s.adj_open_at(date)
    }

    pub fn is_st(&self, id: u32, date: Date) -> bool {
        match self.st.get(&id) {
            None => false,
            Some(v) => {
                let p = v.partition_point(|x| x.0 <= date);
                if p == 0 {
                    false
                } else {
                    let (s, e) = v[p - 1];
                    date >= s && date <= e
                }
            }
        }
    }

    pub fn factor_at(&self, id: u32, date: Date) -> f64 {
        match self.adj.get(&id) {
            None => 1.0,
            Some(v) => {
                if v.is_empty() {
                    return 1.0;
                }
                let p = v.partition_point(|x| x.0 <= date);
                if p == 0 {
                    // 首个事件日之前沿用最早已知因子（因子是阶梯函数）
                    v[0].1
                } else {
                    v[p - 1].1
                }
            }
        }
    }

    /// 后复权收益率（close * adj_factor）。
    pub fn hfq_ret(&self, id: u32, date: Date, lookback: usize) -> Option<f64> {
        if lookback == 0 {
            return None;
        }
        let s = self.series.get(id as usize)?.as_ref()?;
        let i = s.idx_at(date)?;
        if i < lookback {
            return None;
        }
        let c0 = s.close[i - lookback];
        let c1 = s.close[i];
        if c0 <= 0.0 || c1 <= 0.0 {
            return None;
        }
        let d0 = s.dates[i - lookback];
        let f0 = self.factor_at(id, d0);
        let f1 = self.factor_at(id, date);
        Some((c1 * f1) / (c0 * f0) - 1.0)
    }

    pub fn is_limit_up(&self, symbol: &str, date: Date, price: f64) -> bool {
        if let Some(id) = self.id_of(symbol) {
            if let Some(l) = self.limits.get(&(id, date)) {
                if let Some(up) = l.up {
                    return price >= up - 1e-6;
                }
            }
        }
        false
    }

    pub fn is_limit_down(&self, symbol: &str, date: Date, price: f64) -> bool {
        if let Some(id) = self.id_of(symbol) {
            if let Some(l) = self.limits.get(&(id, date)) {
                if let Some(dn) = l.down {
                    return price <= dn + 1e-6;
                }
            }
        }
        false
    }

    /// 指数择时：index close >= SMA(window) → Some(true)。数据不足返回 None。
    pub fn index_risk_on(&self, code: &str, date: Date, window: usize) -> Option<bool> {
        if window == 0 {
            return None;
        }
        let series = self.index.get(code)?;
        let p = series.partition_point(|x| x.0 <= date);
        if p == 0 {
            return None;
        }
        let i = p - 1;
        if i + 1 < window {
            return None;
        }
        let sma: f64 = series[i + 1 - window..=i].iter().map(|x| x.1).sum::<f64>() / window as f64;
        Some(series[i].1 >= sma)
    }
}
