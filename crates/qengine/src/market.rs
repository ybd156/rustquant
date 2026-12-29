//! 内存行情：按标的存日线序列，另含涨跌停、ST、市值、复权因子、指数。

use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::time::Instant;

use anyhow::{anyhow, Result};
use qcore::{Date, Limit};
use qdata::Store;

/// 是否处于 DB-only 模式：数据根带 `.db_only` 标记，或原始清单与 `stock/` 目录均缺失。
/// DB-only 下分片库是唯一真源：不尝试从原始 parquet 同步/回退，快照失效后直接从库重建。
pub fn is_db_only_store(store: &Store) -> bool {
    qcore::paths::is_db_only_root(&store.root)
        || (!store.root.join("manifest.json").is_file() && !store.root.join("stock").is_dir())
}

/// 快照 key 的数据版本部分：只依赖分片库自身（sync_state / meta.duckdb）与备用源指纹，
/// 不读取任何原始行情文件（manifest.json、stock/1d、ext_data 之外的原始文件）的 mtime/size，
/// 因此原始数据删除后 key 保持稳定、快照失效后可从 DB-only 重建。
pub fn snapshot_identity(store: &Store, db_path: &std::path::Path, spare_fp: &str) -> String {
    let version = store
        .manifest_version()
        .unwrap_or_else(|_| "unknown".to_string());
    let meta_fp = std::fs::read_to_string(db_path.join("sync_state"))
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        // 文件缺失时直接从分片库 meta 读同步指纹（raw_version|core_sig|synced_at）。
        .or_else(|| qdata::db::Db::read_sync_state(db_path))
        .or_else(|| {
            std::fs::metadata(db_path.join("meta.duckdb"))
                .ok()
                .and_then(|m| {
                    m.modified().ok().map(|t| {
                        let ns = t
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos())
                            .unwrap_or(0);
                        format!("mtime:{ns}:{}", m.len())
                    })
                })
        })
        .unwrap_or_else(|| "none".to_string());
    format!("{version}|meta={meta_fp}|spare={spare_fp}")
}

/// 轻量 FNV-1a 哈希器：用于 (u32, Date) 键的大表（涨跌停/市值），
/// 比 std 默认 SipHash 快数倍，显著缩短 DB/快照载入时间。
#[derive(Default, Clone, Copy)]
pub struct FastHasher {
    hash: u64,
}
impl Hasher for FastHasher {
    fn finish(&self) -> u64 {
        self.hash
    }
    fn write(&mut self, bytes: &[u8]) {
        let mut h = if self.hash == 0 {
            0xcbf29ce484222325
        } else {
            self.hash
        };
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        self.hash = h;
    }
}

pub type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;

/// 一次载入的来源与耗时（用于桌面端/CLI 展示真实数据源，不再假装「首次运行」）。
#[derive(Clone, Debug)]
pub struct LoadInfo {
    /// 实际数据源：二进制快照 / DuckDB 数据库 / Parquet 直读
    pub source: &'static str,
    /// 细节：快照或数据库路径；回退时写明原因
    pub detail: String,
    /// 本次载入耗时（秒）
    pub secs: f64,
    /// 是否命中持久化快照
    pub snapshot_hit: bool,
    /// 是否因 DuckDB 文件被其它进程占用而回退 Parquet 直读（可后台重试切回数据库）
    pub lock_conflict: bool,
}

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
    pub limits: FastMap<(u32, Date), Limit>,
    pub st: HashMap<u32, Vec<(Date, Date)>>,
    pub mv: FastMap<(u32, Date), f64>,
    pub list_dates: HashMap<u32, Date>,
    pub adj: HashMap<u32, Vec<(Date, f64)>>,
    pub index: HashMap<String, Vec<(Date, f64)>>,
}

impl MarketData {
    /// 统一入口：返回行情数据与载入来源/耗时信息。
    ///
    /// 顺序：
    /// 1) 持久化二进制快照（`.cache/snapshots/`，按数据版本/区间/指数代码做 key，不碰 DuckDB 锁）；
    /// 2) 只读打开 DuckDB 分片库（必要时短暂持写锁同步核心数据集后释放），载入成功后写快照；
    /// 3) 数据库不可用（未建库 / 被占用 / 出错）时回退 Parquet 直读，并在 `detail` 中写明原因。
    /// 设置环境变量 `RUSTQUANT_NO_DB=1` 可强制走 Parquet。
    pub fn load_with_info(
        store: &Store,
        start: Date,
        end: Date,
        index_codes: &[String],
    ) -> Result<(MarketData, LoadInfo)> {
        Self::load_impl(store, start, end, index_codes, true)
    }

    /// 只从快照 / DuckDB 库载入（**不回落** Parquet 直读）；引擎任务（滚动验证等）使用。
    /// 快照优先（不碰 DuckDB 锁），否则只读打开 DuckDB 分片库载入并写快照；
    /// 两者都不可用时直接报错，忽略 `RUSTQUANT_NO_DB`。
    pub fn load_snapshot_or_db(
        store: &Store,
        start: Date,
        end: Date,
        index_codes: &[String],
    ) -> Result<MarketData> {
        Self::load_impl(store, start, end, index_codes, false).map(|(md, _)| md)
    }

    fn load_impl(
        store: &Store,
        start: Date,
        end: Date,
        index_codes: &[String],
        allow_parquet: bool,
    ) -> Result<(MarketData, LoadInfo)> {
        let t0 = Instant::now();
        if allow_parquet && std::env::var("RUSTQUANT_NO_DB").ok().as_deref() == Some("1") {
            let mut md = Self::load_parquet(store, start, end, index_codes)?;
            md.apply_spare_overlay(&store.root, start, end);
            return Ok((
                md,
                LoadInfo {
                    source: "Parquet 直读",
                    detail: "环境变量 RUSTQUANT_NO_DB=1".to_string(),
                    secs: t0.elapsed().as_secs_f64(),
                    snapshot_hit: false,
                    lock_conflict: false,
                },
            ));
        }
        let db_path = store.db_dir();
        let db_only = Self::is_db_only_store(store);
        // 备用源日线指纹（t85）：`ext_data/spare_daily` 变化时快照自动失效重建。
        let spare_fp = qrealtime::daily::spare_fingerprint(&store.root);
        // 分片库每次同步会写 `sync_state`（raw_version|core_sig|synced_at）：
        // 把它并入快照 key，数据更新后旧快照自动失效；读取小文件即可，不打开 DuckDB、不碰锁。
        let make_key = |db_path: &std::path::Path| -> String {
            let ver_key = Self::snapshot_identity(store, db_path, &spare_fp);
            crate::snapshot::snapshot_key(db_path, &ver_key, start, end, index_codes)
        };
        let key = make_key(&db_path);
        let snap_path = crate::snapshot::snapshot_path(&db_path, &key);

        // 1) 快照优先
        if snap_path.exists() {
            match crate::snapshot::load(&snap_path, &key) {
                Ok(mut md) => {
                    md.apply_spare_overlay(&store.root, start, end);
                    return Ok((
                        md,
                        LoadInfo {
                            source: "二进制快照",
                            detail: snap_path.display().to_string(),
                            secs: t0.elapsed().as_secs_f64(),
                            snapshot_hit: true,
                            lock_conflict: false,
                        },
                    ));
                }
                Err(e) => {
                    eprintln!("[qdata] 快照不可用（将重建）: {e:#}");
                    let _ = std::fs::remove_file(&snap_path);
                }
            }
        }

        // 2) DuckDB 只读载入
        // DB-only：库是唯一真源，直接只读打开（不触发从原始 parquet 的同步，避免源文件缺失时误重建）。
        let db_load = if db_only {
            match qdata::db::Db::open_readonly(&db_path) {
                Ok(db) => Self::load_from_db(&db, start, end, index_codes),
                Err(e) => Err(e),
            }
        } else {
            Self::load_from_db_path(store, &db_path, start, end, index_codes)
        };
        match db_load {
            Ok(mut md) => {
                md.apply_spare_overlay(&store.root, start, end);
                let load_secs = t0.elapsed().as_secs_f64();
                let detail = db_path.display().to_string();
                let ts = Instant::now();
                // 本次载入可能刚完成一次同步并更新了 `sync_state`：用最新状态重算 key，
                // 否则会把快照写在旧 key 下，下次启动仍会 miss 并重复载入 DuckDB。
                let save_key = make_key(&db_path);
                let save_path = crate::snapshot::snapshot_path(&db_path, &save_key);
                if let Err(e) = crate::snapshot::save(&save_path, &save_key, &md) {
                    eprintln!("[qdata] 写入快照失败（不影响本次载入）: {e:#}");
                } else {
                    eprintln!(
                        "[qdata] 已写入二进制快照 {}（{:.2}s）",
                        save_path.display(),
                        ts.elapsed().as_secs_f64()
                    );
                }
                Ok((
                    md,
                    LoadInfo {
                        source: "DuckDB 数据库",
                        detail,
                        secs: load_secs,
                        snapshot_hit: false,
                        lock_conflict: false,
                    },
                ))
            }
            Err(e) => {
                if db_only {
                    return Err(anyhow!(
                        "DB-only 模式：分片库不可用且不回退原始 parquet（{}）: {e:#}",
                        db_path.display()
                    ));
                }
                if !allow_parquet {
                    return Err(anyhow!(
                        "快照与 DuckDB 库均不可用（引擎任务不回退 Parquet 直读）: {e:#}"
                    ));
                }
                let lock_conflict = qdata::db::is_lock_err(&e);
                eprintln!("[qdata] DuckDB 缓存不可用，回退 Parquet 直读: {e:#}");
                let mut md = Self::load_parquet(store, start, end, index_codes)?;
                md.apply_spare_overlay(&store.root, start, end);
                Ok((
                    md,
                    LoadInfo {
                        source: "Parquet 直读",
                        detail: format!("DuckDB 不可用：{e:#}"),
                        secs: t0.elapsed().as_secs_f64(),
                        snapshot_hit: false,
                        lock_conflict,
                    },
                ))
            }
        }
    }

    /// 兼容旧调用：只返回行情数据（不关心来源/耗时）。
    /// 把 `ext_data/spare_daily` 中区间内的备用源日线叠加到已载入的行情上（t85）：
    /// 新增交易日直接追加；已有交易日以备用源覆盖 OHLCV，并同步涨跌停/总市值；
    /// 最后重算前复权价。没有备用源文件时是空操作。
    pub fn apply_spare_overlay(&mut self, root: &std::path::Path, start: Date, end: Date) {
        let bars = match qrealtime::daily::read_spare_range(root, start as i64, end as i64) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[qdata] 备用日线读取失败（忽略）: {e:#}");
                return;
            }
        };
        if bars.is_empty() {
            return;
        }
        let mut touched: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for b in bars {
            let date = qcore::ts_to_date(b.ts);
            if date < start || date > end {
                continue;
            }
            let id = match self.symbol_id.get(&b.symbol) {
                Some(id) => *id,
                None => {
                    let id = self.symbols.len() as u32;
                    self.symbols.push(b.symbol.clone());
                    self.symbol_id.insert(b.symbol.clone(), id);
                    self.series.push(Some(Series::default()));
                    id
                }
            };
            let idx = id as usize;
            if self.series.len() <= idx {
                self.series.resize_with(idx + 1, || None);
            }
            let s = self.series[idx].get_or_insert_with(Series::default);
            match s.dates.binary_search(&date) {
                Ok(i) => {
                    s.open[i] = b.open;
                    s.high[i] = b.high;
                    s.low[i] = b.low;
                    s.close[i] = b.close;
                    s.volume[i] = b.volume;
                    s.amount[i] = b.amount;
                }
                Err(pos) => {
                    s.dates.insert(pos, date);
                    s.open.insert(pos, b.open);
                    s.high.insert(pos, b.high);
                    s.low.insert(pos, b.low);
                    s.close.insert(pos, b.close);
                    s.volume.insert(pos, b.volume);
                    s.amount.insert(pos, b.amount);
                }
            }
            if b.limit_up.is_some() || b.limit_down.is_some() {
                let old = self.limits.get(&(id, date)).copied().unwrap_or_default();
                self.limits.insert(
                    (id, date),
                    Limit {
                        up: b.limit_up.or(old.up),
                        down: b.limit_down.or(old.down),
                    },
                );
            }
            if let Some(mv) = b.total_mv {
                self.mv.insert((id, date), mv);
            }
            touched.insert(id);
        }
        for id in touched {
            if let Some(Some(s)) = self.series.get(id as usize) {
                for &d in &s.dates {
                    if d < start || d > end {
                        continue;
                    }
                    let list = self.day_symbols.entry(d).or_default();
                    if !list.contains(&id) {
                        list.push(id);
                    }
                }
            }
        }
        self.fill_adj_prices();
    }

    /// 兼容旧调用：只返回行情数据（不关心来源/耗时）。
    pub fn load(
        store: &Store,
        start: Date,
        end: Date,
        index_codes: &[String],
    ) -> Result<MarketData> {
        Self::load_with_info(store, start, end, index_codes).map(|(md, _)| md)
    }

    /// 只读打开（必要时短暂同步核心数据集后释放写锁）指定路径的 DuckDB 库并载入行情。
    pub fn load_from_db_path(
        store: &Store,
        db_path: &std::path::Path,
        start: Date,
        end: Date,
        index_codes: &[String],
    ) -> Result<MarketData> {
        // 回测/选股只依赖核心数据集（日线、涨跌停、市值、复权、ST、主表、日历、指数），
        // 不同步分钟线、新闻等大表，避免首次回测在后台重建全部数据。
        let db = qdata::db::Db::open_core_readonly(store, db_path, |_| {})?;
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
            limits: FastMap::default(),
            st: HashMap::new(),
            mv: FastMap::default(),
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

        // 6) 复权因子（事件表，全量；前复权锚点取数据最新因子，不随 end 截断）
        let adj = db.adj_all()?;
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

    /// 前复权价：`k = factor(date) / factor_ref`，`factor_ref` 取该标的**全部已载入复权事件
    /// 的最新因子**（= 数据最新交易日的因子），与回测区间 `[start, end]` 无关。
    ///
    /// 因此同一根 bar 在任意窗口、任意分段下的复权价一致（一次跑完 == 分段续跑）。
    /// 调用方须载入全量复权事件（`load_from_db` / `load_parquet` 已保证）；若只载到 `end`，
    /// 锚点会随窗口滚动，续跑时已成交持仓被换尺度估值 → 断点假跳。
    pub fn fill_adj_prices(&mut self) {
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
            let anchor = self
                .adj
                .get(&(id as u32))
                .and_then(|v| v.last())
                .map(|x| x.1)
                .filter(|f| *f > 0.0)
                .unwrap_or(1.0);
            let mut ao = Vec::with_capacity(n);
            let mut ac = Vec::with_capacity(n);
            for i in 0..n {
                let f = self.factor_at(id as u32, s.dates[i]);
                let k = f / anchor;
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
            limits: FastMap::default(),
            st: HashMap::new(),
            mv: FastMap::default(),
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

        // 2) 涨跌停价（与 DB 路径 `limits_range` 对齐：只保留 [start, end] 窗口内、
        //    已载入标的的行，并跳过涨跌停价全空的占位行——DB 同步 SQL 以
        //    `limit_up IS NOT NULL OR limit_down IS NOT NULL` 过滤，`to_limit` 再把
        //    NaN/≤0 归一为 None）
        for year in start_year..=end_year {
            let file = format!("reference/price_limits/{year}.parquet");
            if !store.has(&file) {
                continue;
            }
            for (sym, d, lim) in store.read_price_limits_year(year)? {
                if d < start || d > end {
                    continue;
                }
                if lim.up.is_none() && lim.down.is_none() {
                    continue;
                }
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

        // 4) 每日总市值（与 DB 路径 `mv_range` 对齐：只保留 [start, end] 窗口内的行）
        for year in start_year..=end_year {
            let file = format!("reference/share_capital_daily/{year}.parquet");
            if !store.has(&file) {
                continue;
            }
            for (sym, d, mv) in store.read_total_mv_year(year)? {
                if d < start || d > end {
                    continue;
                }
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

        // 6) 复权因子（全量事件：锚点取数据最新因子，不能只载到 end；按 asof 取最近一次）
        let last_year = store.daily_years().into_iter().max().unwrap_or(end_year);
        for year in 2011..=last_year.max(end_year) {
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

#[cfg(test)]
mod overlay_tests {
    use super::*;
    use qrealtime::daily::{write_spare_date, SpareBar};

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("qengine_overlay_{tag}_{nanos}"))
    }

    #[test]
    fn apply_spare_overlay_inserts_new_day_and_overrides_ohlcv() {
        let root = temp_root("insert");
        let _ = std::fs::remove_dir_all(&root);
        let d29 = qcore::parse_date("2026-12-29").unwrap();
        let d28 = qcore::parse_date("2026-12-28").unwrap();
        let bars = vec![
            SpareBar {
                ts: d29 as i64 * 86_400_000,
                symbol: "000001.XSHE".into(),
                open: 12.0,
                high: 12.3,
                low: 11.9,
                close: 12.2,
                volume: 1_000_000.0,
                amount: 12_200_000.0,
                limit_up: Some(13.27),
                limit_down: Some(10.85),
                total_shares: Some(19_405_918_198.0),
                float_shares: None,
                total_mv: Some(236_752_202_015.6),
                circ_mv: None,
                turnover_rate: Some(0.45),
                source: "tencent_snapshot".into(),
                quality: "snapshot".into(),
            },
            SpareBar {
                ts: d28 as i64 * 86_400_000,
                symbol: "000001.XSHE".into(),
                open: 11.5,
                high: 12.1,
                low: 11.4,
                close: 12.08,
                volume: 87_369_600.0,
                amount: 1_052_725_679.0,
                limit_up: Some(13.27),
                limit_down: Some(10.85),
                total_shares: None,
                float_shares: None,
                total_mv: Some(234_423_000_000.0),
                circ_mv: None,
                turnover_rate: Some(0.45),
                source: "tencent_snapshot".into(),
                quality: "snapshot".into(),
            },
        ];
        write_spare_date(&root, "2026-12-29", &bars[..1]).unwrap();
        write_spare_date(&root, "2026-12-28", &bars[1..]).unwrap();

        let mut md = MarketData {
            symbols: Vec::new(),
            symbol_id: HashMap::new(),
            series: Vec::new(),
            day_symbols: BTreeMap::new(),
            limits: FastMap::default(),
            st: HashMap::new(),
            mv: FastMap::default(),
            list_dates: HashMap::new(),
            adj: HashMap::new(),
            index: HashMap::new(),
        };
        // 已有 12-28 的旧行情，应被备用源覆盖；12-29 是新增交易日。
        let id = 0u32;
        md.symbols.push("000001.XSHE".into());
        md.symbol_id.insert("000001.XSHE".into(), id);
        md.series.push(Some(Series {
            dates: vec![d28],
            open: vec![1.0],
            high: vec![1.0],
            low: vec![1.0],
            close: vec![1.0],
            volume: vec![1.0],
            amount: vec![1.0],
            ..Default::default()
        }));
        md.day_symbols.insert(d28, vec![id]);

        md.apply_spare_overlay(&root, d28, d29);
        let s = md.series[0].as_ref().unwrap();
        assert_eq!(s.dates, vec![d28, d29]);
        assert_eq!(s.close[0], 12.08);
        assert_eq!(s.close[1], 12.2);
        assert_eq!(md.day_symbols.get(&d29).unwrap(), &vec![id]);
        assert_eq!(md.limits.get(&(id, d29)).unwrap().up, Some(13.27));
        assert_eq!(md.mv.get(&(id, d29)).copied(), Some(236_752_202_015.6));
        // 前复权价已重算（无因子时等于原始价）。
        assert!((s.adj_close[1] - 12.2).abs() < 1e-9);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_spare_overlay_is_silent_noop_when_spare_dir_missing() {
        // DB-only 标记目录没有 ext_data/spare_daily：叠加应为空操作，不报错、不改动行情。
        let root = temp_root("missing_spare");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            qcore::paths::db_only_marker_path(&root),
            qcore::paths::db_only_marker_content(None),
        )
        .unwrap();
        let d = qcore::parse_date("2026-12-29").unwrap();
        let mut md = MarketData {
            symbols: vec!["000001.XSHE".into()],
            symbol_id: HashMap::from([("000001.XSHE".to_string(), 0u32)]),
            series: vec![Some(Series {
                dates: vec![d],
                open: vec![1.0],
                high: vec![1.0],
                low: vec![1.0],
                close: vec![1.0],
                volume: vec![1.0],
                amount: vec![1.0],
                ..Default::default()
            })],
            day_symbols: BTreeMap::from([(d, vec![0u32])]),
            limits: FastMap::default(),
            st: HashMap::new(),
            mv: FastMap::default(),
            list_dates: HashMap::new(),
            adj: HashMap::new(),
            index: HashMap::new(),
        };
        md.apply_spare_overlay(&root, d, d);
        let s = md.series[0].as_ref().unwrap();
        assert_eq!(s.dates, vec![d]);
        assert_eq!(s.close, vec![1.0]);
        assert_eq!(md.day_symbols.get(&d).unwrap(), &vec![0u32]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn db_only_store_detection() {
        let raw = temp_root("raw_layout");
        let _ = std::fs::remove_dir_all(&raw);
        std::fs::create_dir_all(raw.join("stock")).unwrap();
        std::fs::write(raw.join("manifest.json"), "{}").unwrap();
        assert!(!is_db_only_store(&Store::new(&raw)));

        let marker = temp_root("marker_layout");
        let _ = std::fs::remove_dir_all(&marker);
        std::fs::create_dir_all(&marker).unwrap();
        std::fs::write(
            qcore::paths::db_only_marker_path(&marker),
            qcore::paths::db_only_marker_content(Some("v2.1")),
        )
        .unwrap();
        assert!(is_db_only_store(&Store::new(&marker)));

        // 原始根被删（空目录）也按 DB-only 处理
        let empty = temp_root("empty_layout");
        let _ = std::fs::remove_dir_all(&empty);
        std::fs::create_dir_all(&empty).unwrap();
        assert!(is_db_only_store(&Store::new(&empty)));
        let _ = std::fs::remove_dir_all(&raw);
        let _ = std::fs::remove_dir_all(&marker);
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn snapshot_identity_is_stable_after_raw_files_removed() {
        let raw = temp_root("snap_raw");
        let db = temp_root("snap_db");
        let _ = std::fs::remove_dir_all(&raw);
        let _ = std::fs::remove_dir_all(&db);
        std::fs::create_dir_all(raw.join("stock")).unwrap();
        std::fs::write(
            raw.join("manifest.json"),
            "{\"manifest_version\":\"v2.20261229.180000\"}",
        )
        .unwrap();
        std::fs::create_dir_all(&db).unwrap();
        std::fs::write(db.join("meta.duckdb"), b"dummy").unwrap();
        std::fs::write(
            db.join("sync_state"),
            "v2.20261229.180000|abc123|2026-12-29T18:00:00+08:00",
        )
        .unwrap();
        let store = Store::new(&raw).with_db_path(&db);
        let before = snapshot_identity(&store, &db, "");
        assert!(before.contains("v2.20261229.180000"), "before = {before}");

        // 删除原始 manifest 与 stock/，只留 .db_only：快照版本 key 不变（不依赖原始文件 mtime/size）
        std::fs::remove_dir_all(raw.join("stock")).unwrap();
        std::fs::remove_file(raw.join("manifest.json")).unwrap();
        std::fs::write(
            qcore::paths::db_only_marker_path(&raw),
            qcore::paths::db_only_marker_content(Some("v2.20261229.180000")),
        )
        .unwrap();
        let after = snapshot_identity(&store, &db, "");
        assert_eq!(before, after);

        // 备用源指纹变化会改变 key（触发重建）；空指纹保持稳定
        assert_ne!(after, snapshot_identity(&store, &db, "daily_20261229.parquet:10:1"));

        // 原始根完全不存在（只剩 DB）时仍从 sync_state 得到版本，key 稳定
        let gone = temp_root("snap_gone");
        let _ = std::fs::remove_dir_all(&gone);
        let store_gone = Store::new(&gone).with_db_path(&db);
        assert_eq!(after, snapshot_identity(&store_gone, &db, ""));
        let _ = std::fs::remove_dir_all(&raw);
        let _ = std::fs::remove_dir_all(&db);
    }
}
