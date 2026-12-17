// Usage (in an empty dir): node jpg.mjs && cargo run -p ep-raw --release --example jpeg_compare -- .
import { writeFileSync } from 'node:fs';
const sharp = (await import(new URL('../../../../../app/node_modules/sharp/dist/index.cjs', import.meta.url).pathname)).default;
const w = 640, h = 480; const src = new Uint8Array(w * h * 3);
let s = 3; const rnd = () => ((s = (Math.imul(s, 1664525) + 1013904223) >>> 0) / 2 ** 32);
for (let y = 0; y < h; y++) for (let x = 0; x < w; x++) for (let c = 0; c < 3; c++) src[(y * w + x) * 3 + c] = Math.round(120 + 90 * Math.sin(x / (9 + c * 3)) * Math.cos(y / 13) + 20 * (rnd() - 0.5));
for (const [o, sub] of [[1, '4:2:0'], [6, '4:2:0'], [3, '4:4:4'], [8, '4:2:0']]) {
  const file = `cam-o${o}.jpg`;
  await sharp(Buffer.from(src), { raw: { width: w, height: h, channels: 3 } }).jpeg({ quality: 92, chromaSubsampling: sub }).withMetadata({ orientation: o }).toFile(file);
  const { data, info } = await sharp(file).autoOrient().removeAlpha().raw().toBuffer({ resolveWithObject: true });
  writeFileSync(`cam-o${o}.u8`, data); console.log(o, info.width, info.height);
}
