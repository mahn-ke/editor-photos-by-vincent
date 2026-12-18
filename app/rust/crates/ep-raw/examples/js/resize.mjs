// Usage (in an empty dir): node resize.mjs && cargo run -p ep-raw --release --example resize_compare -- .
import { writeFileSync } from 'node:fs';
const sharp = (await import(new URL('../../../../../app/node_modules/sharp/dist/index.cjs', import.meta.url).pathname)).default;
let s = 7;
const rnd = () => ((s = (Math.imul(s, 1664525) + 1013904223) >>> 0) / 2 ** 32);
for (const [w, h, nw, nh, name] of [[1440, 1080, 320, 240, 'down'], [1210, 910, 1200, 905, 'near'], [1180, 890, 1200, 905, 'up']]) {
    const src = new Uint8Array(w * h * 3);
    for (let y = 0; y < h; y++) for (let x = 0; x < w; x++) for (let c = 0; c < 3; c++)
        src[(y * w + x) * 3 + c] = Math.max(0, Math.min(255, Math.round(128 + 80 * Math.sin(x / (7 + c)) * Math.cos(y / 11) + 30 * (rnd() - 0.5))));
    const out = await sharp(Buffer.from(src), { raw: { width: w, height: h, channels: 3 } }).resize({ width: nw, height: nh, fit: 'fill' }).raw().toBuffer();
    writeFileSync(`rs-${name}-src.u8`, src); writeFileSync(`rs-${name}-out.u8`, out);
}
console.log('ok');
for (const [w, h, nw, nh, name] of [[360, 480, 320, 427, 'cover1'], [1440, 1081, 320, 240, 'cover2'], [1920, 1440, 320, 240, 'cover3']]) {
    const src = new Uint8Array(w * h * 3);
    for (let y = 0; y < h; y++) for (let x = 0; x < w; x++) for (let c = 0; c < 3; c++)
        src[(y * w + x) * 3 + c] = Math.max(0, Math.min(255, Math.round(128 + 80 * Math.sin(x / (7 + c)) * Math.cos(y / 11) + 30 * (rnd() - 0.5))));
    const out = await sharp(Buffer.from(src), { raw: { width: w, height: h, channels: 3 } }).resize(nw, nh).raw().toBuffer();
    writeFileSync(`rs-${name}-src.u8`, src); writeFileSync(`rs-${name}-out.u8`, out);
}
