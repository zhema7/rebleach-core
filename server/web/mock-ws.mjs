#!/usr/bin/env node
/**
 * Rebleach Web 查看端本地 mock（零依赖，仅用于前端联调 / 静态验证）
 *
 * 用法：
 *   node server/web/mock-ws.mjs --port 8099
 *   node server/web/mock-ws.mjs --port 8099 --h264 /tmp/mock.h264   # 带真实 H.264 画面
 *   ffmpeg -f lavfi -i testsrc=size=640x360:rate=15 -t 4 \
 *          -c:v libx264 -profile:v baseline -tune zerolatency -g 15 \
 *          -x264-params aud=1 -f h264 /tmp/mock.h264
 *
 * 然后浏览器打开 http://127.0.0.1:8099/viewer?ticket=mock
 *
 * 它实现的协议与 server/src/main.rs 的 viewer 中继一致：
 *   - WS /ws?ticket=...  升级（任意非空票据）
 *   - 下行 {type:"viewer_joined"} / {type:"media_config"} / ControlMsg JSON
 *   - 下行 RBF1 二进制媒体帧（kind 0 视频 Annex-B，kind 1 PCM s16le）
 *   - 上行只接受 hello / ping / media_feedback / request_keyframe，并统计 feedback 次数
 */
import http from "node:http";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const argv = process.argv.slice(2);
const argOf = (name, fallback) => {
  const i = argv.indexOf(name);
  return i >= 0 && argv[i + 1] ? argv[i + 1] : fallback;
};
const PORT = Number(argOf("--port", "8099"));
const H264 = argOf("--h264", "");
const GUIDE = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/* ---------------- H.264 Annex-B 按 AUD 切分访问单元 ---------------- */
function splitAccessUnits(buf) {
  const starts = [];
  for (let i = 0; i + 3 < buf.length; i++) {
    if (buf[i] === 0 && buf[i + 1] === 0 && buf[i + 2] === 1) starts.push(i);
  }
  const units = [];
  let cur = [];
  for (let k = 0; k < starts.length; k++) {
    const s = starts[k];
    const e = k + 1 < starts.length ? starts[k + 1] : buf.length;
    const nal = buf[s + 3] & 0x1f;
    if (nal === 9 && cur.length) {
      units.push(Buffer.concat(cur));
      cur = [];
    }
    cur.push(buf.subarray(s, e));
  }
  if (cur.length) units.push(Buffer.concat(cur));
  return units.map((u) => ({ data: u, key: u.includes(Buffer.from([0, 0, 1, 0x65])) || u.includes(Buffer.from([0, 0, 1, 0x25])) }));
}

const videoUnits = H264 ? splitAccessUnits(fs.readFileSync(H264)) : [];
if (H264) console.log(`[mock] 载入 ${videoUnits.length} 个访问单元：${H264}`);

/* ---------------- 帧编解码 ---------------- */
function frameHeader(opcode, len) {
  if (len < 126) return Buffer.from([0x80 | opcode, len]);
  if (len < 65536) {
    const h = Buffer.alloc(4);
    h[0] = 0x80 | opcode;
    h[1] = 126;
    h.writeUInt16BE(len, 2);
    return h;
  }
  const h = Buffer.alloc(10);
  h[0] = 0x80 | opcode;
  h[1] = 127;
  h.writeBigUInt64BE(BigInt(len), 2);
  return h;
}
const wsSend = (sock, opcode, payload) => {
  try { sock.write(Buffer.concat([frameHeader(opcode, payload.length), payload])); } catch (_) {}
};
const sendJson = (sock, obj) => wsSend(sock, 1, Buffer.from(JSON.stringify(obj)));
const sendMedia = (sock, buf) => wsSend(sock, 2, buf);

function parseFrames(buf) {
  const frames = [];
  for (;;) {
    if (buf.length < 2) break;
    const b0 = buf[0], b1 = buf[1];
    const opcode = b0 & 0x0f;
    const masked = (b1 & 0x80) !== 0;
    let len = b1 & 0x7f;
    let off = 2;
    if (len === 126) {
      if (buf.length < 4) break;
      len = buf.readUInt16BE(2);
      off = 4;
    } else if (len === 127) {
      if (buf.length < 10) break;
      len = Number(buf.readBigUInt64BE(2));
      off = 10;
    }
    const need = off + (masked ? 4 : 0) + len;
    if (buf.length < need) break;
    let payload = buf.subarray(off + (masked ? 4 : 0), need);
    if (masked) {
      const key = buf.subarray(off, off + 4);
      const out = Buffer.alloc(len);
      for (let i = 0; i < len; i++) out[i] = payload[i] ^ key[i % 4];
      payload = out;
    }
    frames.push({ opcode, payload: Buffer.from(payload) });
    buf = buf.subarray(need);
  }
  return { frames, rest: buf };
}

function mediaFrame(kind, flags, seq, f1, f2, payload, tsMs = 0) {
  const h = Buffer.alloc(22);
  h.write("RBF1", 0, "ascii");
  h[4] = kind;
  h[5] = flags;
  h.writeUInt32BE(seq >>> 0, 6);
  h.writeBigUInt64BE(BigInt(tsMs), 8);
  h.writeUInt16BE(f1, 16);
  h.writeUInt16BE(f2, 18);
  return Buffer.concat([h, payload]);
}

/* ---------------- 会话 ---------------- */
let seq = 0;
function attachSession(sock) {
  const stats = { feedback: 0, pings: 0, keyframes: 0 };
  sendJson(sock, {
    type: "viewer_joined",
    viewer: "vmock01",
    session_id: "smock",
    device_id: "200000001",
    mode: "view",
    agent_online: true,
  });
  sendJson(sock, { type: "media_config", audio: { sample_rate: 48000, channels: 2 } });
  sendJson(sock, { t: "monitors", list: [{ index: 0, name: "Mock Display", width: 640, height: 360, primary: true }] });

  const timers = [];
  // 视频：15fps 循环推 H.264 访问单元
  if (videoUnits.length) {
    let i = 0;
    const t0 = Date.now();
    timers.push(setInterval(() => {
      const u = videoUnits[i % videoUnits.length];
      i++;
      sendMedia(sock, mediaFrame(0, u.key ? 1 : 0, ++seq, 640, 360, u.data, Date.now() - t0));
    }, 66));
  }
  // 音频：20ms 一帧 48kHz 双声道静音 PCM（验证 AudioWorklet 路径）
  const silence = Buffer.alloc(48000 * 0.02 * 2 * 2);
  timers.push(setInterval(() => {
    sendMedia(sock, mediaFrame(1, 0, ++seq, 48000, 2, silence, Date.now() % 100000));
  }, 20));
  // 统计
  timers.push(setInterval(() => {
    sendJson(sock, { t: "stats", fps: videoUnits.length ? 15 : 0, kbps: videoUnits.length ? 1800 : 0, buffered: 0 });
    console.log(`[mock] 会话统计 feedback=${stats.feedback} ping=${stats.pings} keyframe_req=${stats.keyframes}`);
  }, 3000));

  return { stats, timers, cleanup() { timers.forEach(clearInterval); } };
}

/* ---------------- HTTP / WS ---------------- */
const server = http.createServer((req, res) => {
  const url = new URL(req.url, `http://${req.headers.host || "127.0.0.1"}`);
  if (url.pathname === "/health") {
    res.writeHead(200, { "content-type": "text/plain" });
    res.end("ok");
    return;
  }
  if (url.pathname === "/viewer" || url.pathname === "/viewer.html") {
    const html = fs.readFileSync(path.join(HERE, "viewer.html"));
    res.writeHead(200, { "content-type": "text/html; charset=utf-8", "cache-control": "no-store" });
    res.end(html);
    return;
  }
  res.writeHead(404, { "content-type": "text/plain" });
  res.end("not found");
});

server.on("upgrade", (req, sock) => {
  const url = new URL(req.url, "http://127.0.0.1");
  const ticket = url.searchParams.get("ticket") || "";
  const auth = req.headers.authorization || "";
  if (url.pathname !== "/ws" || (!ticket && !auth.startsWith("Bearer "))) {
    sock.write("HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n");
    sock.destroy();
    return;
  }
  const key = req.headers["sec-websocket-key"];
  const accept = crypto.createHash("sha1").update(key + GUIDE).digest("base64");
  sock.write(
    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n" +
      `Sec-WebSocket-Accept: ${accept}\r\n\r\n`
  );
  console.log(`[mock] viewer 已连接 ticket=${ticket || "(header)"}`);

  const session = attachSession(sock);
  let buf = Buffer.alloc(0);
  sock.on("data", (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    const { frames, rest } = parseFrames(buf);
    buf = rest;
    for (const f of frames) {
      if (f.opcode === 8) {
        session.cleanup();
        sock.end();
        return;
      }
      if (f.opcode !== 1) continue;
      let msg;
      try { msg = JSON.parse(f.payload.toString()); } catch (_) { continue; }
      switch (msg.t) {
        case "ping":
          sendJson(sock, { t: "pong", t_ms: msg.t_ms });
          session.stats.pings++;
          break;
        case "media_feedback":
          session.stats.feedback++;
          break;
        case "request_keyframe":
          session.stats.keyframes++;
          break;
        case "hello":
          sendJson(sock, { t: "hello", proto: 1, caps: ["webcodecs", "audio-worklet"] });
          break;
        default:
          console.log("[mock] 未识别/被服务端拒绝的上行消息", msg);
      }
    }
  });
  sock.on("error", () => {});
  sock.on("close", () => { session.cleanup(); console.log("[mock] viewer 断开"); });
});

server.listen(PORT, "127.0.0.1", () => {
  console.log(`[mock] http://127.0.0.1:${PORT}/viewer?ticket=mock`);
  if (!videoUnits.length) console.log("[mock] 未提供 --h264，本次只验证控制/状态/音频链路");
});
