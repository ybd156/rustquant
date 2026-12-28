//! 行情内存数据的紧凑二进制快照（无第三方依赖的自定义格式）。
//!
//! 目的：从 DuckDB 载入一次后把 `MarketData` 写成 `.cache/snapshots/market_<hash>.bin`，
//! 之后桌面端 / CLI 启动直接读快照（不碰 DuckDB 锁，可多进程并发），
//! 数据版本（manifest_version）变化时 key 变化，自动重建。

use std::collections::BTreeMap;
use std::fs::File;
use std::hash::BuildHasherDefault;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use qcore::{Date, Limit};

use crate::market::{FastMap, MarketData, Series};

const MAGIC: &[u8; 6] = b"RQMD3\0";
/// 快照格式版本。2：前复权锚点改为「数据最新因子」（载入全量复权事件），旧格式快照作废。
const FORMAT: u32 = 2;
const CHUNK: usize = 2048;

/// FNV-1a 64 位哈希（仅用于快照文件名/校验，不用于安全场景）。
pub fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// 快照 key：数据库路径 + 库结构版本 + 原始数据版本 + 区间 + 指数代码。
pub fn snapshot_key(
    db_path: &Path,
    raw_version: &str,
    start: Date,
    end: Date,
    index_codes: &[String],
) -> String {
    format!(
        "fmt={}|schema={}|db={}|ver={}|start={}|end={}|idx={}",
        FORMAT,
        qdata::db::SCHEMA_VERSION,
        db_path.display(),
        raw_version,
        start,
        end,
        index_codes.join(",")
    )
}

pub fn snapshot_path(db_path: &Path, key: &str) -> PathBuf {
    let base = db_path
        .parent()
        .map(|p| p.join("snapshots"))
        .unwrap_or_else(|| db_path.join("snapshots"));
    base.join(format!("market_{:016x}.bin", fnv1a(key)))
}

// ---------------------------------------------------------------------------
// 写
// ---------------------------------------------------------------------------

fn w_u8<W: Write>(w: &mut W, v: u8) -> Result<()> {
    w.write_all(&[v])?;
    Ok(())
}
fn w_u32<W: Write>(w: &mut W, v: u32) -> Result<()> {
    w.write_all(&v.to_le_bytes())?;
    Ok(())
}
fn w_i32<W: Write>(w: &mut W, v: i32) -> Result<()> {
    w.write_all(&v.to_le_bytes())?;
    Ok(())
}
fn w_str<W: Write>(w: &mut W, s: &str) -> Result<()> {
    w_u32(w, s.len() as u32)?;
    w.write_all(s.as_bytes())?;
    Ok(())
}
fn w_i32s<W: Write>(w: &mut W, v: &[i32]) -> Result<()> {
    let mut buf = Vec::with_capacity(CHUNK * 4);
    for chunk in v.chunks(CHUNK) {
        buf.clear();
        for x in chunk {
            buf.extend_from_slice(&x.to_le_bytes());
        }
        w.write_all(&buf)?;
    }
    Ok(())
}
fn w_u32s<W: Write>(w: &mut W, v: &[u32]) -> Result<()> {
    let mut buf = Vec::with_capacity(CHUNK * 4);
    for chunk in v.chunks(CHUNK) {
        buf.clear();
        for x in chunk {
            buf.extend_from_slice(&x.to_le_bytes());
        }
        w.write_all(&buf)?;
    }
    Ok(())
}
fn w_f64s<W: Write>(w: &mut W, v: &[f64]) -> Result<()> {
    let mut buf = Vec::with_capacity(CHUNK * 8);
    for chunk in v.chunks(CHUNK) {
        buf.clear();
        for x in chunk {
            buf.extend_from_slice(&x.to_le_bytes());
        }
        w.write_all(&buf)?;
    }
    Ok(())
}

/// 原子写入快照：先写临时文件再改名，避免并发进程读到半截文件。
pub fn save(path: &Path, key: &str, md: &MarketData) -> Result<()> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)
            .with_context(|| format!("无法创建快照目录 {}", p.display()))?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let res = (|| -> Result<()> {
        let f = File::create(&tmp)?;
        let mut w = BufWriter::with_capacity(1 << 20, f);
        w.write_all(MAGIC)?;
        w_u32(&mut w, FORMAT)?;
        w_str(&mut w, key)?;

        // 符号表
        w_u32(&mut w, md.symbols.len() as u32)?;
        for s in &md.symbols {
            w_str(&mut w, s)?;
        }

        // 日线序列
        w_u32(&mut w, md.series.len() as u32)?;
        for ser in &md.series {
            match ser {
                None => w_u8(&mut w, 0)?,
                Some(s) => {
                    w_u8(&mut w, 1)?;
                    let n = s.dates.len() as u32;
                    w_u32(&mut w, n)?;
                    w_i32s(&mut w, &s.dates)?;
                    w_f64s(&mut w, &s.open)?;
                    w_f64s(&mut w, &s.high)?;
                    w_f64s(&mut w, &s.low)?;
                    w_f64s(&mut w, &s.close)?;
                    w_f64s(&mut w, &s.volume)?;
                    w_f64s(&mut w, &s.amount)?;
                    w_f64s(&mut w, &s.adj_open)?;
                    w_f64s(&mut w, &s.adj_close)?;
                }
            }
        }

        // 每日标的列表
        w_u32(&mut w, md.day_symbols.len() as u32)?;
        for (d, ids) in &md.day_symbols {
            w_i32(&mut w, *d)?;
            w_u32(&mut w, ids.len() as u32)?;
            w_u32s(&mut w, ids)?;
        }

        // 涨跌停价（行式 24 字节/条）
        w_u32(&mut w, md.limits.len() as u32)?;
        {
            let mut buf = Vec::with_capacity(CHUNK * 24);
            for ((id, d), lim) in &md.limits {
                buf.extend_from_slice(&id.to_le_bytes());
                buf.extend_from_slice(&d.to_le_bytes());
                buf.extend_from_slice(&lim.up.unwrap_or(f64::NAN).to_le_bytes());
                buf.extend_from_slice(&lim.down.unwrap_or(f64::NAN).to_le_bytes());
                if buf.len() >= CHUNK * 24 {
                    w.write_all(&buf)?;
                    buf.clear();
                }
            }
            if !buf.is_empty() {
                w.write_all(&buf)?;
            }
        }

        // ST 区间
        w_u32(&mut w, md.st.len() as u32)?;
        for (id, v) in &md.st {
            w_u32(&mut w, *id)?;
            w_u32(&mut w, v.len() as u32)?;
            let mut buf = Vec::with_capacity(CHUNK * 8);
            for (s, e) in v {
                buf.extend_from_slice(&s.to_le_bytes());
                buf.extend_from_slice(&e.to_le_bytes());
                if buf.len() >= CHUNK * 8 {
                    w.write_all(&buf)?;
                    buf.clear();
                }
            }
            if !buf.is_empty() {
                w.write_all(&buf)?;
            }
        }

        // 每日总市值（行式 16 字节/条）
        w_u32(&mut w, md.mv.len() as u32)?;
        {
            let mut buf = Vec::with_capacity(CHUNK * 16);
            for ((id, d), val) in &md.mv {
                buf.extend_from_slice(&id.to_le_bytes());
                buf.extend_from_slice(&d.to_le_bytes());
                buf.extend_from_slice(&val.to_le_bytes());
                if buf.len() >= CHUNK * 16 {
                    w.write_all(&buf)?;
                    buf.clear();
                }
            }
            if !buf.is_empty() {
                w.write_all(&buf)?;
            }
        }

        // 上市日期
        w_u32(&mut w, md.list_dates.len() as u32)?;
        for (id, d) in &md.list_dates {
            w_u32(&mut w, *id)?;
            w_i32(&mut w, *d)?;
        }

        // 复权因子事件
        w_u32(&mut w, md.adj.len() as u32)?;
        for (id, v) in &md.adj {
            w_u32(&mut w, *id)?;
            w_u32(&mut w, v.len() as u32)?;
            let mut buf = Vec::with_capacity(CHUNK * 12);
            for (d, f) in v {
                buf.extend_from_slice(&d.to_le_bytes());
                buf.extend_from_slice(&f.to_le_bytes());
                if buf.len() >= CHUNK * 12 {
                    w.write_all(&buf)?;
                    buf.clear();
                }
            }
            if !buf.is_empty() {
                w.write_all(&buf)?;
            }
        }

        // 指数日线
        w_u32(&mut w, md.index.len() as u32)?;
        for (code, v) in &md.index {
            w_str(&mut w, code)?;
            w_u32(&mut w, v.len() as u32)?;
            let mut buf = Vec::with_capacity(CHUNK * 12);
            for (d, c) in v {
                buf.extend_from_slice(&d.to_le_bytes());
                buf.extend_from_slice(&c.to_le_bytes());
                if buf.len() >= CHUNK * 12 {
                    w.write_all(&buf)?;
                    buf.clear();
                }
            }
            if !buf.is_empty() {
                w.write_all(&buf)?;
            }
        }

        w.flush()?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        // 并发写入时目标可能已存在：Windows 上 rename 可替换，失败则忽略（已有可用快照）
        let _ = std::fs::remove_file(&tmp);
        if !path.exists() {
            return Err(anyhow::Error::from(e)
                .context(format!("无法写入快照 {}", path.display())));
        }
    }
    // 清理其他快照：最多保留 3 个最近使用的 market_*.bin（含当前），避免多区间/旧版本快照占满磁盘。
    if let Some(dir) = path.parent() {
        let cur_name = path.file_name().map(|s| s.to_os_string());
        let mut others: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.file_name().map(|s| s.to_os_string()) == cur_name {
                    continue;
                }
                let is_snap = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| n.starts_with("market_") && n.ends_with(".bin"))
                    .unwrap_or(false);
                if !is_snap {
                    continue;
                }
                if let Ok(meta) = ent.metadata() {
                    if let Ok(mtime) = meta.modified() {
                        others.push((mtime, p));
                    }
                }
            }
        }
        others.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, p) in others.into_iter().skip(2) {
            let _ = std::fs::remove_file(&p);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 读
// ---------------------------------------------------------------------------

struct Rd {
    r: BufReader<File>,
}

impl Rd {
    fn u8(&mut self) -> Result<u8> {
        let mut b = [0u8; 1];
        self.r.read_exact(&mut b)?;
        Ok(b[0])
    }
    fn u32(&mut self) -> Result<u32> {
        let mut b = [0u8; 4];
        self.r.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    fn i32(&mut self) -> Result<i32> {
        let mut b = [0u8; 4];
        self.r.read_exact(&mut b)?;
        Ok(i32::from_le_bytes(b))
    }
    fn f64(&mut self) -> Result<f64> {
        let mut b = [0u8; 8];
        self.r.read_exact(&mut b)?;
        Ok(f64::from_le_bytes(b))
    }
    fn str(&mut self) -> Result<String> {
        let n = self.u32()? as usize;
        if n > 64 * 1024 * 1024 {
            bail!("快照损坏：字符串长度异常 {n}");
        }
        let mut b = vec![0u8; n];
        self.r.read_exact(&mut b)?;
        Ok(String::from_utf8(b)?)
    }
    fn i32s(&mut self, n: usize) -> Result<Vec<i32>> {
        let mut out = Vec::with_capacity(n);
        let mut buf = [0u8; CHUNK * 4];
        let mut left = n;
        while left > 0 {
            let take = left.min(CHUNK);
            let bytes = &mut buf[..take * 4];
            self.r.read_exact(bytes)?;
            for c in bytes.chunks_exact(4) {
                out.push(i32::from_le_bytes([c[0], c[1], c[2], c[3]]));
            }
            left -= take;
        }
        Ok(out)
    }
    fn u32s(&mut self, n: usize) -> Result<Vec<u32>> {
        let mut out = Vec::with_capacity(n);
        let mut buf = [0u8; CHUNK * 4];
        let mut left = n;
        while left > 0 {
            let take = left.min(CHUNK);
            let bytes = &mut buf[..take * 4];
            self.r.read_exact(bytes)?;
            for c in bytes.chunks_exact(4) {
                out.push(u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
            }
            left -= take;
        }
        Ok(out)
    }
    fn f64s(&mut self, n: usize) -> Result<Vec<f64>> {
        let mut out = Vec::with_capacity(n);
        let mut buf = [0u8; CHUNK * 8];
        let mut left = n;
        while left > 0 {
            let take = left.min(CHUNK);
            let bytes = &mut buf[..take * 8];
            self.r.read_exact(bytes)?;
            for c in bytes.chunks_exact(8) {
                out.push(f64::from_le_bytes([
                    c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7],
                ]));
            }
            left -= take;
        }
        Ok(out)
    }
}

/// 读取快照；key 不匹配或文件损坏返回 Err（调用方回退 DB）。
pub fn load(path: &Path, key: &str) -> Result<MarketData> {
    let f = File::open(path).with_context(|| format!("无法打开快照 {}", path.display()))?;
    let mut rd = Rd {
        r: BufReader::with_capacity(1 << 20, f),
    };
    let mut magic = [0u8; 6];
    rd.r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        bail!("快照魔数不匹配");
    }
    if rd.u32()? != FORMAT {
        bail!("快照格式版本不匹配");
    }
    let got_key = rd.str()?;
    if got_key != key {
        bail!("快照 key 不匹配");
    }

    // 符号表
    let nsym = rd.u32()? as usize;
    if nsym > 1_000_000 {
        bail!("快照损坏：符号数量异常 {nsym}");
    }
    let mut symbols = Vec::with_capacity(nsym);
    let mut symbol_id = std::collections::HashMap::with_capacity(nsym);
    for id in 0..nsym {
        let s = rd.str()?;
        symbol_id.insert(s.clone(), id as u32);
        symbols.push(s);
    }

    // 日线序列
    let nser = rd.u32()? as usize;
    if nser > 1_000_000 {
        bail!("快照损坏：序列数量异常 {nser}");
    }
    let mut series: Vec<Option<Series>> = Vec::with_capacity(nser);
    for _ in 0..nser {
        let present = rd.u8()?;
        if present == 0 {
            series.push(None);
            continue;
        }
        let n = rd.u32()? as usize;
        if n > 50_000_000 {
            bail!("快照损坏：序列长度异常 {n}");
        }
        let dates = rd.i32s(n)?;
        let open = rd.f64s(n)?;
        let high = rd.f64s(n)?;
        let low = rd.f64s(n)?;
        let close = rd.f64s(n)?;
        let volume = rd.f64s(n)?;
        let amount = rd.f64s(n)?;
        let adj_open = rd.f64s(n)?;
        let adj_close = rd.f64s(n)?;
        series.push(Some(Series {
            dates,
            open,
            high,
            low,
            close,
            volume,
            amount,
            adj_open,
            adj_close,
        }));
    }

    // 每日标的列表
    let nday = rd.u32()? as usize;
    if nday > 100_000 {
        bail!("快照损坏：交易日数量异常 {nday}");
    }
    let mut day_symbols: BTreeMap<Date, Vec<u32>> = BTreeMap::new();
    for _ in 0..nday {
        let d = rd.i32()?;
        let n = rd.u32()? as usize;
        let ids = rd.u32s(n)?;
        day_symbols.insert(d, ids);
    }

    // 涨跌停价
    let nlim = rd.u32()? as usize;
    let mut limits: FastMap<(u32, Date), Limit> =
        FastMap::with_capacity_and_hasher(nlim, BuildHasherDefault::default());
    {
        let mut buf = vec![0u8; CHUNK * 24];
        let mut left = nlim;
        while left > 0 {
            let take = left.min(CHUNK);
            let bytes = &mut buf[..take * 24];
            rd.r.read_exact(bytes)?;
            for c in bytes.chunks_exact(24) {
                let id = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                let d = i32::from_le_bytes([c[4], c[5], c[6], c[7]]);
                let up = f64::from_le_bytes([c[8], c[9], c[10], c[11], c[12], c[13], c[14], c[15]]);
                let down = f64::from_le_bytes([
                    c[16], c[17], c[18], c[19], c[20], c[21], c[22], c[23],
                ]);
                limits.insert(
                    (id, d),
                    Limit {
                        up: if up.is_nan() { None } else { Some(up) },
                        down: if down.is_nan() { None } else { Some(down) },
                    },
                );
            }
            left -= take;
        }
    }

    // ST 区间
    let nst = rd.u32()? as usize;
    let mut st: std::collections::HashMap<u32, Vec<(Date, Date)>> =
        std::collections::HashMap::with_capacity(nst);
    for _ in 0..nst {
        let id = rd.u32()?;
        let n = rd.u32()? as usize;
        let mut v = Vec::with_capacity(n);
        let mut buf = [0u8; CHUNK * 8];
        let mut left = n;
        while left > 0 {
            let take = left.min(CHUNK);
            let bytes = &mut buf[..take * 8];
            rd.r.read_exact(bytes)?;
            for c in bytes.chunks_exact(8) {
                let s = i32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                let e = i32::from_le_bytes([c[4], c[5], c[6], c[7]]);
                v.push((s, e));
            }
            left -= take;
        }
        st.insert(id, v);
    }

    // 每日总市值
    let nmv = rd.u32()? as usize;
    let mut mv: FastMap<(u32, Date), f64> =
        FastMap::with_capacity_and_hasher(nmv, BuildHasherDefault::default());
    {
        let mut buf = vec![0u8; CHUNK * 16];
        let mut left = nmv;
        while left > 0 {
            let take = left.min(CHUNK);
            let bytes = &mut buf[..take * 16];
            rd.r.read_exact(bytes)?;
            for c in bytes.chunks_exact(16) {
                let id = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                let d = i32::from_le_bytes([c[4], c[5], c[6], c[7]]);
                let val = f64::from_le_bytes([c[8], c[9], c[10], c[11], c[12], c[13], c[14], c[15]]);
                mv.insert((id, d), val);
            }
            left -= take;
        }
    }

    // 上市日期
    let nld = rd.u32()? as usize;
    let mut list_dates = std::collections::HashMap::with_capacity(nld);
    for _ in 0..nld {
        let id = rd.u32()?;
        let d = rd.i32()?;
        list_dates.insert(id, d);
    }

    // 复权因子事件
    let nadj = rd.u32()? as usize;
    let mut adj: std::collections::HashMap<u32, Vec<(Date, f64)>> =
        std::collections::HashMap::with_capacity(nadj);
    for _ in 0..nadj {
        let id = rd.u32()?;
        let n = rd.u32()? as usize;
        let mut v = Vec::with_capacity(n);
        let mut buf = [0u8; CHUNK * 12];
        let mut left = n;
        while left > 0 {
            let take = left.min(CHUNK);
            let bytes = &mut buf[..take * 12];
            rd.r.read_exact(bytes)?;
            for c in bytes.chunks_exact(12) {
                let d = i32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                let f = f64::from_le_bytes([c[4], c[5], c[6], c[7], c[8], c[9], c[10], c[11]]);
                v.push((d, f));
            }
            left -= take;
        }
        adj.insert(id, v);
    }

    // 指数日线
    let nidx = rd.u32()? as usize;
    let mut index: std::collections::HashMap<String, Vec<(Date, f64)>> =
        std::collections::HashMap::with_capacity(nidx);
    for _ in 0..nidx {
        let code = rd.str()?;
        let n = rd.u32()? as usize;
        let mut v = Vec::with_capacity(n);
        let mut buf = [0u8; CHUNK * 12];
        let mut left = n;
        while left > 0 {
            let take = left.min(CHUNK);
            let bytes = &mut buf[..take * 12];
            rd.r.read_exact(bytes)?;
            for c in bytes.chunks_exact(12) {
                let d = i32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                let val = f64::from_le_bytes([c[4], c[5], c[6], c[7], c[8], c[9], c[10], c[11]]);
                v.push((d, val));
            }
            left -= take;
        }
        index.insert(code, v);
    }

    // 尾部校验：文件长度应与内容一致
    let mut extra = [0u8; 1];
    if rd.r.read(&mut extra).unwrap_or(0) != 0 {
        return Err(anyhow!("快照尾部存在多余数据"));
    }

    Ok(MarketData {
        symbols,
        symbol_id,
        series,
        day_symbols,
        limits,
        st,
        mv,
        list_dates,
        adj,
        index,
    })
}
