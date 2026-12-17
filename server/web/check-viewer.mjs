// 静态检查 server/web/viewer.html 的内联脚本与 AudioWorklet 源码
import fs from "node:fs";
import { execFileSync } from "node:child_process";

const file = process.argv[2];
const html = fs.readFileSync(file, "utf8");
const scripts = [...html.matchAll(/<script>([\s\S]*?)<\/script>/g)].map((m) => m[1]);
if (scripts.length === 0) {
  console.error("FAIL: 未找到内联 <script>");
  process.exit(1);
}
let n = 0;
for (const [i, src] of scripts.entries()) {
  const p = `/tmp/viewer-script-${i}.js`;
  fs.writeFileSync(p, src);
  execFileSync(process.execPath, ["--check", p], { stdio: "inherit" });
  n++;
}
// AudioWorklet 源码在模板字符串里，单独抽出做语法检查
const worklet = html.match(/const WORKLET_SRC = `([\s\S]*?)`;/);
if (!worklet) {
  console.error("FAIL: 未找到 WORKLET_SRC");
  process.exit(1);
}
fs.writeFileSync("/tmp/viewer-worklet.js", worklet[1]);
execFileSync(process.execPath, ["--check", "/tmp/viewer-worklet.js"], { stdio: "inherit" });

// 关键契约断言（防止改动时漏掉必需能力）
const must = [
  ["Authorization 说明", /Authorization: Bearer/],
  ["ticket 查询参数", /ticket=/],
  ["WebCodecs 解码", /new VideoDecoder/],
  ["Annex-B", /format: "annexb"/],
  ["AudioWorklet", /audioWorklet\.addModule/],
  ["MediaFeedback", /media_feedback/],
  ["ping", /t: "ping"/],
  ["RBF1 头", /RBF1/],
  ["分片重组", /flags & 0x02/],
  ["Safari 降级提示", /Safari 16\.4 以下/],
  ["只读样式", /pointer-events:none/],
  ["分辨率展示", /stRes/],
  ["FPS 展示", /stFps/],
  ["码率展示", /stKbps/],
];
let bad = 0;
for (const [name, re] of must) {
  if (!re.test(html)) {
    console.error(`FAIL: 缺少 ${name}`);
    bad++;
  }
}
console.log(`OK: ${n} 个内联脚本 + worklet 语法通过，${must.length - bad}/${must.length} 项契约断言通过`);
process.exit(bad ? 1 : 0);
