// Minimal browser-environment shim for executing the vendored hexin-v.js token generator
// inside an embedded JS engine (boa_engine) without any DOM/Node runtime.
// Pure ES5 so it runs on any ES5.1+ engine.
var __hexin_out = [];
function __hexin_token() {
  return __hexin_out.length ? __hexin_out[__hexin_out.length - 1] : "";
}
var console = {
  log: function () {
    var s = "";
    for (var i = 0; i < arguments.length; i++) s += String(arguments[i]);
    __hexin_out.push(s);
  },
  info: function () {},
  warn: function () {},
  error: function () {},
  debug: function () {}
};
function __hexin_el(tag) {
  return {
    tagName: String(tag || "div").toUpperCase(),
    nodeName: String(tag || "div").toUpperCase(),
    style: {},
    currentStyle: {},
    childNodes: [],
    children: [],
    parentNode: null,
    innerHTML: "",
    outerHTML: "",
    textContent: "",
    href: "",
    src: "",
    type: "",
    value: "",
    width: 0,
    height: 0,
    documentElement: {},
    body: {},
    setAttribute: function () {},
    getAttribute: function () { return null; },
    removeAttribute: function () {},
    appendChild: function (c) { return c; },
    removeChild: function (c) { return c; },
    insertBefore: function (c) { return c; },
    addEventListener: function () {},
    removeEventListener: function () {},
    attachEvent: function () {},
    detachEvent: function () {},
    getContext: function () { return null; },
    getElementsByTagName: function () { return []; },
    getElementById: function () { return null; },
    getBoundingClientRect: function () { return { top: 0, left: 0, width: 0, height: 0 }; },
    focus: function () {},
    click: function () {}
  };
}
var __hexin_loc = {
  href: "http://q.10jqka.com.cn/",
  protocol: "http:",
  host: "q.10jqka.com.cn",
  hostname: "q.10jqka.com.cn",
  port: "",
  pathname: "/",
  search: "",
  hash: "",
  referrer: "http://q.10jqka.com.cn/"
};
var document = {
  createElement: function (t) { return __hexin_el(t); },
  createTextNode: function (t) { return { textContent: String(t) }; },
  getElementsByTagName: function () { return []; },
  getElementById: function () { return null; },
  addEventListener: function () {},
  removeEventListener: function () {},
  attachEvent: function () {},
  detachEvent: function () {},
  write: function () {},
  documentElement: __hexin_el("html"),
  body: __hexin_el("body"),
  head: __hexin_el("head"),
  cookie: "",
  referrer: "http://q.10jqka.com.cn/",
  location: __hexin_loc,
  readyState: "complete",
  compatMode: "CSS1Compat",
  charset: "UTF-8",
  characterSet: "UTF-8",
  title: ""
};
var navigator = {
  userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36",
  appVersion: "5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36",
  appName: "Netscape",
  appCodeName: "Mozilla",
  platform: "Win32",
  vendor: "Google Inc.",
  language: "zh-CN",
  languages: ["zh-CN", "zh"],
  plugins: [],
  mimeTypes: [],
  javaEnabled: function () { return false; },
  doNotTrack: null,
  webdriver: false,
  maxTouchPoints: 0,
  cookieEnabled: true,
  onLine: true
};
var location = __hexin_loc;
var screen = {
  width: 1920,
  height: 1080,
  availWidth: 1920,
  availHeight: 1040,
  colorDepth: 24,
  pixelDepth: 24
};
var history = { length: 1 };
var localStorage = {
  _v: {},
  getItem: function (k) { return Object.prototype.hasOwnProperty.call(this._v, k) ? this._v[k] : null; },
  setItem: function (k, v) { this._v[k] = String(v); },
  removeItem: function (k) { delete this._v[k]; },
  clear: function () { this._v = {}; }
};
var sessionStorage = localStorage;
var __hexin_timer_id = 0;
function setTimeout() { return ++__hexin_timer_id; }
function clearTimeout() {}
function setInterval() { return ++__hexin_timer_id; }
function clearInterval() {}
var window = globalThis;
window.document = document;
window.navigator = navigator;
window.location = location;
window.screen = screen;
window.history = history;
window.localStorage = localStorage;
window.sessionStorage = sessionStorage;
window.window = window;
window.self = window;
window.top = window;
window.parent = window;
