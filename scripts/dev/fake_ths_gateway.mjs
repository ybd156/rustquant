#!/usr/bin/env node
// 假同花顺网关（仅本地开发 / 截图 / 联调验证用，不连接任何券商）。
//
// 用法：node scripts/dev/fake_ths_gateway.mjs [--port 19312] [--disconnected]
// 实现与 luffy953/ths-trade 相同的 REST 形状：
//   GET  /v1/health  /v1/balance  /v1/positions  /v1/entrusts  /v1/deals
//   POST /v1/buy     /v1/sell     /v1/cancel
// 默认返回「网关在线 + 券商已登录」的数据；--disconnected 模拟券商客户端未登录。

import http from "node:http";

const args = process.argv.slice(2);
const getArg = (name, def) => {
  const i = args.indexOf(name);
  return i >= 0 && args[i + 1] ? args[i + 1] : def;
};
const port = Number(getArg("--port", process.env.THS_FAKE_PORT || "19312"));
const disconnected = args.includes("--disconnected");

const ACCOUNT = "8886381233";
const health = {
  ok: true,
  service: "shipan_ths_gateway",
  version: "1.0.0",
  connected: !disconnected,
  account: disconnected ? null : ACCOUNT,
  license: { ok: true, expire_date: "2027-06-30 23:59:59", remaining_days: 184 },
};

const balance = {
  ok: true,
  data: [
    {
      account: ACCOUNT,
      available_cash: 52340.18,
      total_cash: 60000.0,
      market_value: 173510.0,
      total_assets: 225850.18,
    },
  ],
};

const positions = {
  ok: true,
  data: [
    {
      symbol: "600519",
      symbol_name: "贵州茅台",
      volume: 100,
      available_volume: 100,
      cost: 1420.5,
      market_price: 1456.0,
      value: 145600.0,
      pnl: 3550.0,
    },
    {
      symbol: "000001",
      symbol_name: "平安银行",
      volume: 2000,
      available_volume: 2000,
      cost: 10.82,
      market_price: 11.06,
      value: 22120.0,
      pnl: 480.0,
    },
    {
      symbol: "510300",
      symbol_name: "沪深300ETF",
      volume: 1500,
      available_volume: 0,
      cost: 3.91,
      market_price: 3.86,
      value: 5790.0,
      pnl: -75.0,
    },
  ],
};

const entrusts = {
  ok: true,
  entrusts: [
    {
      entrust_no: "202612280001",
      symbol: "000001",
      symbol_name: "平安银行",
      price: 11.02,
      volume: 500,
      filled: 500,
      direction: "买入",
      status: "已成",
      entrust_time: "2026-12-28 09:35:12",
    },
    {
      entrust_no: "202612280002",
      symbol: "510300",
      symbol_name: "沪深300ETF",
      price: 3.9,
      volume: 1500,
      filled: 0,
      direction: "买入",
      status: "已报",
      entrust_time: "2026-12-28 10:02:41",
    },
  ],
};

let seq = 100;
const send = (res, code, obj) => {
  const body = JSON.stringify(obj);
  res.writeHead(code, { "Content-Type": "application/json; charset=utf-8", "Content-Length": Buffer.byteLength(body) });
  res.end(body);
};

const readBody = (req) =>
  new Promise((resolve) => {
    let buf = "";
    req.on("data", (c) => (buf += c));
    req.on("end", () => {
      try {
        resolve(buf ? JSON.parse(buf) : {});
      } catch {
        resolve(null);
      }
    });
  });

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url, `http://127.0.0.1:${port}`);
  const p = url.pathname;
  console.log(`${new Date().toISOString()} ${req.method} ${p}`);
  if (req.method === "GET") {
    if (p === "/v1/health") return send(res, 200, health);
    if (p === "/v1/balance") return send(res, 200, balance);
    if (p === "/v1/positions") return send(res, 200, positions);
    if (p === "/v1/entrusts") return send(res, 200, entrusts);
    if (p === "/v1/deals") return send(res, 200, { ok: true, data: [] });
    return send(res, 404, { ok: false, error: "not found" });
  }
  if (req.method === "POST") {
    const body = await readBody(req);
    if (body === null) return send(res, 400, { ok: false, error: "invalid json" });
    if (p === "/v1/buy" || p === "/v1/sell") {
      if (disconnected) return send(res, 200, { ok: false, error: "券商未登录" });
      seq += 1;
      return send(res, 200, {
        ok: true,
        elapsedMs: 2.14,
        symbol: body.symbol,
        price: body.price,
        amount: body.amount,
        entrust_no: `FAKE${seq}`,
        message: "已报",
      });
    }
    if (p === "/v1/cancel") {
      if (disconnected) return send(res, 200, { ok: false, error: "券商未登录" });
      return send(res, 200, { ok: true, message: "已撤单" });
    }
    return send(res, 404, { ok: false, error: "not found" });
  }
  send(res, 405, { ok: false, error: "method not allowed" });
});

server.listen(port, "127.0.0.1", () => {
  console.log(`fake ths gateway listening on http://127.0.0.1:${port} (disconnected=${disconnected})`);
});
