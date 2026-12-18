// Usage (in an empty dir): node gen.mjs . && cargo run -p ep-raw --release --example js_compare -- .
// Synthetic inputs + JS reference outputs for the ep-raw comparison (no real photos)
import { writeFileSync } from 'node:fs';
import path from 'node:path';
const APP = new URL('../../../../../app/', import.meta.url).pathname;
const raw = await import(path.join(APP, 'src/raw.js'));
const sharp = (await import(path.join(APP, 'node_modules/sharp/dist/index.cjs'))).default;
const out = process.argv[2] ?? '.';
let s = 12345;
const rnd = () => ((s = (Math.imul(s, 1664525) + 1013904223) >>> 0) / 2 ** 32);
const f32 = (name, a) => writeFileSync(path.join(out, name), Buffer.from(a.buffer, a.byteOffset, a.byteLength));
const u8 = (name, a) => writeFileSync(path.join(out, name), Buffer.from(a));

// 1. buildBaseline: a linear scene, the "JPEG" a tone-mapped crop of it (already 320 wide, so
// sharp's resize is the identity)
const W0 = 1300, H0 = 980;
const dev = { width: W0, height: H0, data: new Float32Array(W0 * H0 * 3) };
for (let y = 0; y < H0; y++) for (let x = 0; x < W0; x++) {
    const j = (y * W0 + x) * 3;
    const checker = ((x >> 5) ^ (y >> 5)) & 1 ? 0.15 : 0;
    const bump = Math.max(0, 0.3 - ((x / W0 - 0.6) ** 2 + (y / H0 - 0.4) ** 2));
    const base = [0.05 + 0.4 * x / W0 + checker + bump, 0.08 + 0.35 * y / H0 + checker * 0.6 + bump * 0.8, 0.1 + 0.2 * (1 - x / W0) + bump * 0.4];
    for (let c = 0; c < 3; c++) dev.data[j + c] = Math.max(0, base[c] * 0.6 + (rnd() - 0.5) * 0.01);
}
f32('dev.f32', dev.data);
const jw = 320, jh = Math.round(H0 / W0 * 320);
const jpeg = new Uint8Array(jw * jh * 3);
const sc = 0.92 * W0 / jw, ox = (W0 / sc - jw) / 2 + 3, oy = (H0 / sc - jh) / 2 - 2;
for (let y = 0; y < jh; y++) for (let x = 0; x < jw; x++) {
    const sx = Math.min(W0 - 1, Math.round((x + ox) * sc)), sy = Math.min(H0 - 1, Math.round((y + oy) * sc));
    for (let c = 0; c < 3; c++) {
        const v = dev.data[(sy * W0 + sx) * 3 + c] * 1.6;
        const t = v < 0.0031308 ? 12.92 * v : 1.055 * v ** (1 / 2.4) - 0.055;
        jpeg[(y * jw + x) * 3 + c] = Math.max(0, Math.min(255, Math.round(t * 240 + (rnd() - 0.5) * 3)));
    }
}
u8('jpeg.u8', jpeg);
const baseline = await raw.buildBaseline(dev, jpeg, jw, jh, { info() {} });

// 2. crop + fitDetail with a lossless "camera JPEG" (PNG: sharp and the image crate decode it
// identically); then the worker's render math on the crop
const crop = raw.cropForBaseline(dev, baseline.alignment);
const camW = crop.width, camH = crop.height;
const cam = new Uint8Array(camW * camH * 3);
const look = raw.applyBaseline(crop, baseline);
for (let i = 0; i < cam.length; i++) {
    const p = Math.floor(i / 3), x = p % camW, y = Math.floor(p / camW);
    cam[i] = Math.max(0, Math.min(255, Math.round(look.data[i] * 255 + 6 * Math.sin(x / 1.7) * Math.cos(y / 2.3))));
}
await sharp(Buffer.from(cam), { raw: { width: camW, height: camH, channels: 3 } }).png().toFile(path.join(out, 'camera.png'));
const detail = await raw.fitDetail(crop, baseline, path.join(out, 'camera.png'));
baseline.sharpen = { gains: detail.gains, cores: detail.cores, detail: detail.detail };
writeFileSync(path.join(out, 'baseline.json'), JSON.stringify(baseline));
// render (camera detail transfer) at the crop's own size
const rendered = raw.applyBaseline(crop, baseline);
const camF = { width: camW, height: camH, data: Float32Array.from(cam, v => v / 255) };
raw.transferDetail(rendered, camF);
const px = new Uint16Array(rendered.data.length);
for (let i = 0; i < px.length; i++) px[i] = Math.round(Math.min(1, Math.max(0, rendered.data[i])) * 65535);
writeFileSync(path.join(out, 'render.u16'), Buffer.from(px.buffer));
// sharpening fallback
const sharpened = raw.applyBaseline(crop, baseline);
raw.sharpen(sharpened, baseline.sharpen.gains, baseline.sharpen.cores);
f32('sharpened.f32', sharpened.data);

// 3. colour
const tags = {
    ColorMatrix1: '1.1648 -0.6376 0.0243 -0.3076 1.1736 0.1491 0.0019 0.1399 0.6466',
    ColorMatrix2: '0.849 -0.2014 -0.1226 -0.585 1.4801 0.1018 -0.186 0.3981 0.4547',
    ForwardMatrix1: '0.552 0.3075 0.1048 0.1175 0.9251 -0.0425 -0.0803 -0.5379 1.4432',
    ForwardMatrix2: '0.6541 0.146 0.1642 0.2584 0.7849 -0.0433 0.0294 -0.4763 1.272',
    CalibrationIlluminant1: 17, CalibrationIlluminant2: 21, AsShotNeutral: '0.5 1 0.7',
};
const tagsXY = { ...tags, AsShotNeutral: undefined, AsShotWhiteXY: '0.3127 0.329', CameraCalibration1: '1.01 0 0 0 1 0 0 0 0.98' };
const m1 = raw.cameraToSrgb(tags), m2 = raw.cameraToSrgb(tagsXY);

// 4. opcode payloads (big-endian lists, little-endian gain table)
const be = [];
const u32 = v => { const b = Buffer.alloc(4); b.writeUInt32BE(v); be.push(b); };
const d64 = v => { const b = Buffer.alloc(8); b.writeDoubleBE(v); be.push(b); };
const fl32 = v => { const b = Buffer.alloc(4); b.writeFloatBE(v); be.push(b); };
u32(4);
for (const [top, left] of [[0, 0], [0, 1], [1, 0], [1, 1]]) {
    const body = []; const save = be.splice(0);
    for (const v of [top, left, 3000, 4000, 0, 1, 2, 2, 3, 4]) u32(v);
    for (const v of [0.5, 1 / 3, 0, 0]) d64(v);
    u32(1);
    for (let k = 0; k < 12; k++) fl32(1 + 0.1 * k + 0.01 * (top * 2 + left));
    const payload = Buffer.concat(be.splice(0)); be.push(...save);
    u32(9); u32(0x01030000); u32(0); u32(payload.length); be.push(payload);
    void body;
}
const gainMaps = 'base64:' + Buffer.concat(be.splice(0)).toString('base64');
u32(1); const wp = []; const save = be.splice(0);
u32(1); for (const v of [1, -0.08, 0.03, -0.005, 0.001, -0.0005, 0.49, 0.51]) d64(v);
const wpayload = Buffer.concat(be.splice(0)); be.push(...save); void wp;
u32(1); u32(0); u32(0); u32(wpayload.length); be.push(wpayload);
const warp = 'base64:' + Buffer.concat(be.splice(0)).toString('base64');
const gt = Buffer.alloc(64 + 3 * 4 * 5 * 4);
gt.writeUInt32LE(3, 0); gt.writeUInt32LE(4, 4); gt.writeDoubleLE(0.5, 8); gt.writeDoubleLE(1 / 3, 16); gt.writeDoubleLE(0, 24); gt.writeDoubleLE(0, 32);
gt.writeUInt32LE(5, 40); [0.2, 0.5, 0.1, 0.1, 0.1].forEach((v, i) => gt.writeFloatLE(v, 44 + i * 4));
for (let i = 0; i < 60; i++) gt.writeFloatLE(1.5 - 0.01 * i, 64 + i * 4);
const table = 'base64:' + gt.toString('base64');
const parsed = { maps: raw.parseGainMaps(gainMaps).map(m => ({ ...m, gains: Array.from(m.gains) })), warp: raw.parseWarp(warp), table: { ...raw.parseGainTable(table), gains: Array.from(raw.parseGainTable(table).gains) } };

// 5. prepareSource's tag-driven corrections on a small camera-RGB image
const small = { width: 96, height: 64, data: new Float32Array(96 * 64 * 3) };
for (let i = 0; i < small.data.length; i++) small.data[i] = 0.02 + 0.9 * rnd() ** 2;
f32('small.f32', small.data);
const tagsFull = { ...tags, NoiseProfile: '0.0001 0.000001 0.00012 0.0000011 0.0001 0.0000009', OpcodeList2: gainMaps, OpcodeList3: warp, ProfileGainTableMap: table, Orientation: 6 };
const toSrgb = raw.cameraToSrgb(tagsFull);
const img = { ...small, data: Float32Array.from(small.data) };
raw.denoise(img, raw.parseNoiseProfile(tagsFull.NoiseProfile), {});
raw.clipToWhite(img, toSrgb.neutral);
const prepared = raw.orient(raw.applyGainTable(raw.applyWarp(raw.applyMatrix(raw.applyGainMaps(img, parsed.maps.map(m => ({ ...m, gains: Float32Array.from(m.gains) }))), toSrgb), raw.parseWarp(warp)), raw.parseGainTable(table)), 6);
f32('prepared.f32', prepared.data);
writeFileSync(path.join(out, 'js.json'), JSON.stringify({ tags, tagsXY, tagsFull, m1: [...m1], n1: m1.neutral, m2: [...m2], n2: m2.neutral, gainMaps, warp, table, parsed, jw, jh, W0, H0, camW, camH, prepared: [prepared.width, prepared.height], detailNoise: detail.noise }));
console.log('ok', JSON.stringify(baseline.alignment), baseline.quality, detail);
