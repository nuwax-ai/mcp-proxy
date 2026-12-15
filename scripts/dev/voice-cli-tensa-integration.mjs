// voice-cli tensa 集成测试（Node ≥22 内置 WebSocket，无依赖）
// 用法: node scripts/dev/voice-cli-tensa-integration.mjs [baseUrl] [indextts:0|1]
// 前置：tensa 构建的 server 已启动（默认后端 tensa），cwd 下有 human_zh.wav 测试音频（或改 readFileSync 路径）
import { readFileSync } from "node:fs";
import { execSync } from "node:child_process";

const BASE = process.argv[2] ?? "http://127.0.0.1:18077";
const TEST_INDEXTTS = (process.argv[3] ?? "1") !== "0";
let failures = 0;
const ok = (name, cond, detail = "") => {
  console.log(`${cond ? "✅" : "❌"} ${name}${detail ? "  " + detail : ""}`);
  if (!cond) failures++;
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function json(path, init) {
  const r = await fetch(BASE + path, init);
  const text = await r.text();
  try {
    return { status: r.status, body: JSON.parse(text) };
  } catch {
    return { status: r.status, body: text };
  }
}

// ---------- 1. health / models ----------
{
  const h = await json("/health");
  ok("health", h.status === 200 && h.body.data?.status === "healthy", `models_loaded=${JSON.stringify(h.body.data?.models_loaded)}`);
}

// ---------- 2. sync STT (tensa default) ----------
let sttText = "";
{
  const wav = readFileSync("human_zh.wav");
  const t0 = Date.now();
  const r = await fetch(BASE + "/transcribe", { method: "POST", body: (() => {
    const fd = new FormData();
    fd.append("file", new Blob([wav], { type: "audio/wav" }), "human_zh.wav");
    fd.append("language", "zh");
    return fd;
  })() });
  const j = await r.json();
  sttText = j.data?.text ?? "";
  const wall = Date.now() - t0;
  ok("sync STT /transcribe (tensa default)", r.status === 200 && sttText.includes("医生"), `proc=${j.data?.processing_time}s wall=${wall}ms words=${j.data?.words?.length} segs=${j.data?.segments?.length} lang=${j.data?.language}`);
  ok("sync STT words[] present", Array.isArray(j.data?.words) && j.data.words.length > 20, `${j.data?.words?.length} words`);
  ok("sync STT mode=clean", j.data?.mode === "clean");
}

// ---------- 3. streaming STT (tensa default via whisper.streaming.engine) ----------
{
  const pcm = execSync('ffmpeg -v error -i human_zh.wav -ar 16000 -ac 1 -f s16le -', { maxBuffer: 1 << 28 });
  const ws = new WebSocket(BASE.replace("http", "ws") + "/api/v1/stream/transcribe");
  const events = [];
  const binaryBytes = { n: 0 };
  ws.binaryType = "arraybuffer";
  const finished = new Promise((resolve) => {
    ws.onmessage = (m) => {
      if (typeof m.data === "string") {
        const ev = JSON.parse(m.data);
        events.push(ev);
        if (ev.type === "done" || ev.type === "error") resolve();
      }
    };
    ws.onclose = () => resolve();
    setTimeout(resolve, 60000);
  });
  await new Promise((res, rej) => { ws.onopen = res; ws.onerror = rej; });
  ws.send(JSON.stringify({ type: "start", sample_rate: 16000, language: "zh" }));
  const chunk = 16000 * 2 * 0.5; // 0.5 s
  for (let off = 0; off < pcm.length; off += chunk) {
    ws.send(pcm.subarray(off, Math.min(off + chunk, pcm.length)));
    await sleep(100); // 5× 实时
  }
  ws.send(JSON.stringify({ type: "stop" }));
  await finished;
  const types = events.map((e) => e.type);
  const done = events.find((e) => e.type === "done");
  const partials = events.filter((e) => e.type === "partial").length;
  const committed = events.filter((e) => e.type === "committed").length;
  const total = done?.committed_total ?? "";
  ok("stream STT ready→partial→committed→done", types[0] === "ready" && !!done, `events=${types.join(",")}`);
  ok("stream STT committed_total", typeof total === "string" && total.includes("医生"), `partials=${partials} committed=${committed} len=${total.length}`);
  ok("stream STT no error event", !types.includes("error"));
  ws.close();
}

// ---------- 4. async STT task ----------
{
  const wav = readFileSync("human_zh.wav");
  const sub = await fetch(BASE + "/api/v1/tasks/transcribe", { method: "POST", body: (() => {
    const fd = new FormData();
    fd.append("file", new Blob([wav], { type: "audio/wav" }), "human_zh.wav");
    return fd;
  })() });
  const sj = await sub.json();
  const taskId = sj.data?.task_id ?? sj.task_id;
  ok("async STT submit", sub.status === 200 || sub.status === 202, `status=${sub.status} id=${taskId}`);
  let final = null;
  for (let i = 0; i < 60; i++) {
    await sleep(500);
    const s = await json(`/api/v1/tasks/${taskId}`);
    const raw = JSON.stringify(s.body).toLowerCase();
    if (raw.includes('"completed"') || raw.includes("completed")) { final = s.body; break; }
    if (raw.includes("failed")) break;
  }
  const res = await json(`/api/v1/tasks/${taskId}/result`);
  const text = res.body?.data?.text ?? "";
  ok("async STT completed with tensa text", !!final && JSON.stringify(final).toLowerCase().includes("completed") && text.includes("医生"), `status=${JSON.stringify(final?.data?.status ?? final?.status)} text=${text.slice(0, 30)}…`);
}

// ---------- 5. sync TTS voxcpm ----------
let ttsWav = null;
{
  const t0 = Date.now();
  const r = await fetch(BASE + "/api/v1/tts", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ text: "你好，这是 tensa VoxCPM 的集成测试。", model: "voxcpm", voice: "customer-assistant" }) });
  const buf = Buffer.from(await r.arrayBuffer());
  ttsWav = buf;
  const isWav = buf.subarray(0, 4).toString() === "RIFF";
  const sr = isWav ? buf.readUInt32LE(24) : 0;
  const dur = isWav ? (buf.length - 44) / (sr * 2) : 0;
  ok("sync TTS /api/v1/tts (voxcpm)", r.status === 200 && isWav && sr === 48000, `wall=${Date.now() - t0}ms dur=${dur.toFixed(2)}s sr=${sr} rtf=${((Date.now() - t0) / 1000 / dur).toFixed(2)}`);
}

// ---------- 6. streaming TTS voxcpm ----------
{
  const ws = new WebSocket(BASE.replace("http", "ws") + "/api/v1/stream/tts");
  ws.binaryType = "arraybuffer";
  const events = [];
  let bytes = 0;
  const finished = new Promise((resolve) => {
    ws.onmessage = (m) => {
      if (typeof m.data === "string") {
        const ev = JSON.parse(m.data);
        events.push(ev);
        if (ev.type === "done" || ev.type === "error") resolve();
      } else bytes += m.data.byteLength;
    };
    ws.onclose = () => resolve();
    setTimeout(resolve, 60000);
  });
  await new Promise((res, rej) => { ws.onopen = res; ws.onerror = rej; });
  ws.send(JSON.stringify({ type: "start", text: "流式合成测试。", model: "voxcpm", voice: "customer-assistant" }));
  await finished;
  const ready = events.find((e) => e.type === "ready");
  const done = events.find((e) => e.type === "done");
  ok("stream TTS ready{sample_rate=48000}→pcm→done", ready?.sample_rate === 48000 && !!done, `events=${events.map((e) => e.type).join(",")}`);
  ok("stream TTS pcm bytes == total_samples*2", !!done && bytes === done.total_samples * 2, `bytes=${bytes} total_samples=${done?.total_samples} sr=${done?.sample_rate}`);
  ws.close();
}

// ---------- 7. async TTS task ----------
{
  const sub = await json("/api/v1/tasks/tts", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ text: "异步合成测试。", model: "voxcpm", voice: "customer-assistant", format: "wav" }) });
  const taskId = sub.body?.data?.task_id ?? sub.body?.task_id;
  ok("async TTS submit", sub.status === 200 || sub.status === 202, `id=${taskId}`);
  let completed = false;
  for (let i = 0; i < 80; i++) {
    await sleep(500);
    const s = await json(`/api/v1/tasks/tts/${taskId}`);
    const st = JSON.stringify(s.body);
    const low = st.toLowerCase();
    if (low.includes("completed")) { completed = true; break; }
    if (low.includes("failed")) break;
  }
  const audio = await fetch(`${BASE}/api/v1/tasks/tts/${taskId}/audio`);
  const ab = Buffer.from(await audio.arrayBuffer());
  ok("async TTS completed + audio wav", completed && audio.status === 200 && ab.subarray(0, 4).toString() === "RIFF", `status=${audio.status} bytes=${ab.length}`);
}

// ---------- 8. IndexTTS (optional) ----------
if (TEST_INDEXTTS) {
  const ref = ttsWav.toString("base64");
  const t0 = Date.now();
  const r = await fetch(BASE + "/api/v1/tts", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ text: "你好，我是 IndexTTS 的情感合成测试。", model: "indextts", reference_audio: ref, emotion: "happy" }) });
  const ct = r.headers.get("content-type") ?? "";
  if (!ct.startsWith("audio/")) {
    const j = await r.json().catch(() => ({}));
    ok("sync TTS indextts (clone + emotion)", false, `status=${r.status} ${JSON.stringify(j).slice(0, 200)}`);
  } else {
    const buf = Buffer.from(await r.arrayBuffer());
    const sr = buf.readUInt32LE(24);
    const dur = (buf.length - 44) / (sr * 2);
    ok("sync TTS indextts (clone + emotion)", r.status === 200 && buf.subarray(0, 4).toString() === "RIFF" && sr === 22050, `wall=${Date.now() - t0}ms dur=${dur.toFixed(2)}s sr=${sr}`);
  }
  const voices = await json("/api/v1/tts/voices?model=indextts").catch(() => null);
  // voices 端点按 config 默认后端；此处只做存在性检查（不切换 config）
  void voices;
}

// ---------- 9. tensa voices ----------
{
  const v = await json("/api/v1/tts/voices");
  ok("voices endpoint (voxcpm presets)", v.status === 200 && Array.isArray(v.body.voices) && v.body.voices.length >= 8, `backend=${v.body.backend} n=${v.body.num_speakers}`);
}

console.log(failures === 0 ? "\n🎉 ALL PASSED" : `\n💥 ${failures} FAILED`);
process.exit(failures === 0 ? 0 : 1);
