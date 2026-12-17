// Usage (after gen.mjs, same dir): node dng.mjs && cargo run -p ep-raw --release --example dng_compare -- .
// A synthetic DNG (RGGB CFA, colour matrices, noise profile, opcode lists, gain table map,
// orientation 6) and JS reference results of the worker's fit and render on it
import { readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';
const APP = new URL('../../../../../app/', import.meta.url).pathname;
const raw = await import(path.join(APP, 'src/raw.js'));
const { resize } = await import(path.join(APP, 'public/edit/pipeline.js'));
const sharp = (await import(path.join(APP, 'node_modules/sharp/dist/index.cjs'))).default;
const js = JSON.parse(readFileSync('js.json', 'utf8'));
const W = 640, H = 480;
let s = 99; const rnd = () => ((s = (Math.imul(s, 1664525) + 1013904223) >>> 0) / 2 ** 32);
const cfa = new Uint16Array(W * H);
for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) {
    const checker = ((x >> 4) ^ (y >> 4)) & 1 ? 0.12 : 0;
    const scene = [0.08 + 0.5 * x / W + checker, 0.1 + 0.4 * y / H + checker, 0.12 + 0.3 * (1 - x / W) + checker * 0.5];
    const c = (y & 1) === 0 ? ((x & 1) === 0 ? 0 : 1) : ((x & 1) === 0 ? 1 : 2);
    const gain = [0.5, 1, 0.7][c];
    cfa[y * W + x] = Math.max(0, Math.min(16383, Math.round((scene[c] * gain * 0.8 + (rnd() - 0.5) * 0.01) * 16383)));
}
const b64 = v => Buffer.from(v.replace(/^base64:/, ''), 'base64');
const entries = [];
const T = { BYTE: 1, ASCII: 2, SHORT: 3, LONG: 4, RATIONAL: 5, UNDEFINED: 7, SRATIONAL: 10, DOUBLE: 12 };
const add = (tag, type, values) => entries.push({ tag, type, values });
const ascii = s => Buffer.from(s + '\0');
const rat = v => [Math.round(v * 10000), 10000];
add(254, T.LONG, [0]); add(256, T.LONG, [W]); add(257, T.LONG, [H]); add(258, T.SHORT, [16]); add(259, T.SHORT, [1]);
add(262, T.SHORT, [32803]); add(271, T.ASCII, ascii('Synthetic')); add(272, T.ASCII, ascii('Test')); add(273, T.LONG, [0]);
add(274, T.SHORT, [6]); add(277, T.SHORT, [1]); add(278, T.LONG, [H]); add(279, T.LONG, [W * H * 2]); add(284, T.SHORT, [1]);
add(33421, T.SHORT, [2, 2]); add(33422, T.BYTE, [0, 1, 1, 2]);
add(50706, T.BYTE, [1, 4, 0, 0]); add(50707, T.BYTE, [1, 1, 0, 0]); add(50708, T.ASCII, ascii('Synthetic Test'));
add(50714, T.LONG, [0]); add(50717, T.LONG, [16383]);
add(50721, T.SRATIONAL, js.tags.ColorMatrix1.split(' ').map(Number).flatMap(rat));
add(50728, T.RATIONAL, [0.5, 1, 0.7].flatMap(rat)); add(50778, T.SHORT, [21]);
add(50964, T.SRATIONAL, js.tags.ForwardMatrix1.split(' ').map(Number).flatMap(rat));
add(51041, T.DOUBLE, [0.0001, 0.000001, 0.00012, 0.0000011, 0.0001, 0.0000009]);
add(51009, T.UNDEFINED, b64(js.gainMaps)); add(51022, T.UNDEFINED, b64(js.warp)); add(52525, T.UNDEFINED, b64(js.table));
entries.sort((a, b) => a.tag - b.tag);
const size = { 1: 1, 2: 1, 3: 2, 4: 4, 5: 8, 7: 1, 10: 8, 12: 8 };
const count = e => (e.type === T.RATIONAL || e.type === T.SRATIONAL ? e.values.length / 2 : e.values.length);
const ifdSize = 2 + entries.length * 12 + 4;
let dataOff = 8 + ifdSize;
const blobs = [];
const ifd = Buffer.alloc(ifdSize);
ifd.writeUInt16LE(entries.length, 0);
const encode = e => {
    const n = e.values.length * (e.type === T.RATIONAL || e.type === T.SRATIONAL ? 4 : size[e.type]);
    const b = Buffer.alloc(n);
    e.values.forEach((v, i) => {
        if (e.type === T.BYTE || e.type === T.ASCII || e.type === T.UNDEFINED) b.writeUInt8(v, i);
        else if (e.type === T.SHORT) b.writeUInt16LE(v, i * 2);
        else if (e.type === T.LONG || e.type === T.RATIONAL) b.writeUInt32LE(v, i * 4);
        else if (e.type === T.SRATIONAL) b.writeInt32LE(v, i * 4);
        else if (e.type === T.DOUBLE) b.writeDoubleLE(v, i * 8);
    });
    return b;
};
const stripEntry = entries.find(e => e.tag === 273);
entries.forEach((e, i) => {
    const o = 2 + i * 12;
    let data = encode(e);
    ifd.writeUInt16LE(e.tag, o); ifd.writeUInt16LE(e.type, o + 2); ifd.writeUInt32LE(count(e), o + 4);
    if (data.length <= 4) data.copy(ifd, o + 8);
    else { ifd.writeUInt32LE(dataOff, o + 8); blobs.push(data); if (data.length % 2) blobs.push(Buffer.alloc(1)); dataOff += data.length + (data.length % 2); }
    e.o = o;
});
ifd.writeUInt32LE(dataOff, stripEntry.o + 8);
const header = Buffer.from([0x49, 0x49, 42, 0, 8, 0, 0, 0]);
writeFileSync('synthetic.dng', Buffer.concat([header, ifd, ...blobs, Buffer.from(cfa.buffer)]));

// JS: the worker's ops (raw-worker.js, inlined: it only runs inside a worker thread)
const tags = await raw.readTags('synthetic.dng');
writeFileSync('dng-tags.json', JSON.stringify(tags));
const dev = await raw.prepareSource('synthetic.dng');
writeFileSync('dng-dev.f32', Buffer.from(dev.data.buffer)); console.log('dev', dev.width, dev.height);
// the "camera JPEG": the developed image tone-mapped, as a JPEG preview (sharp-resized) and a PNG
const look = Uint8Array.from(dev.data, v => Math.max(0, Math.min(255, Math.round(255 * Math.min(1, 1.5 * v) ** 0.6))));
await sharp(Buffer.from(look), { raw: { width: dev.width, height: dev.height, channels: 3 } }).png().toFile('dng-camera.png');
const pw = 360, ph = 480;
const preview = await sharp(Buffer.from(look), { raw: { width: dev.width, height: dev.height, channels: 3 } }).resize(pw, ph).raw().toBuffer();
writeFileSync('dng-preview.u8', preview);
const baseline = await raw.buildBaseline(dev, new Uint8Array(preview), pw, ph, { info() {} });
const crop = raw.cropForBaseline(dev, baseline.alignment);
const { gains, cores, detail } = await raw.fitDetail(crop, baseline, 'dng-camera.png');
baseline.sharpen = { gains, cores, detail };
const scale = Math.min(1, Math.sqrt(1.6e6 / (crop.width * crop.height)));
const small = resize(crop, Math.round(crop.width * scale), Math.round(crop.height * scale));
writeFileSync('dng-preview.f32', Buffer.from(small.data.buffer));
writeFileSync('dng-fit.json', JSON.stringify({ baseline, width: small.width, height: small.height, cropWidth: crop.width, cropHeight: crop.height }));
// render at a slightly different size (fitEdges path) without the camera JPEG (sharpen path)
let rdev = await raw.prepareSource('synthetic.dng');
let rlook = raw.applyBaseline(raw.cropForBaseline(rdev, baseline.alignment), baseline);
raw.sharpen(rlook, baseline.sharpen.gains, baseline.sharpen.cores);
const px = new Uint16Array(rlook.data.length);
for (let i = 0; i < px.length; i++) px[i] = Math.round(Math.min(1, Math.max(0, rlook.data[i])) * 65535);
writeFileSync('dng-render.u16', Buffer.from(px.buffer));
console.log('crop', crop.width, crop.height, 'alignment', JSON.stringify(baseline.alignment), 'quality', JSON.stringify(baseline.quality), 'sharpen', JSON.stringify(baseline.sharpen));
