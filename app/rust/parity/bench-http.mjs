#!/usr/bin/env node
// HTTP workload "http_save" for lang-ports/editor-photos/bench: the full save path of a server
// (download the original from the fake Immich, decode, render at full resolution, encode the JPEG
// with EXIF/ICC, upload, stack, write metadata) measured from the outside.
//
//   node app/rust/parity/bench-http.mjs bench http_save --lang js|rust [--iters 5] [--bin path] [--js-app <f94bfff checkout>/app] [--size 4000x3000]
//
// Starts the fake Immich (app/test/fake-immich.js) with one synthetic original, starts the server
// (`node app/main.js` or the Rust binary) as a child process, signs in, saves once untimed (warm-up),
// then times `iters` saves: POST /api/edit/:id/save + polling /api/jobs/:id until done (each
// version is discarded again, untimed). Prints ONE JSON line in the BENCH-SPEC format; `max_rss_mb`
// is the peak RSS of the SERVER process (sampled with `ps` every 50 ms), not of this driver, so do
// not wrap this script in /usr/bin/time. Go has no server: no go line for this workload.
import { execFileSync } from 'node:child_process';
import path from 'node:path';
import { Browser, DEFAULT_RUST_BIN, addSyntheticPhoto, fnv1a, generateLibrary, jsApp, removeDir, sharp, startImmich, startServer, tempDir } from './lib.mjs';

const RECIPE = { geometry: { angle: 1.5 }, adjust: { contrast: 0.2, pop: 0.2, shadows: 0.2, saturation: 0.1, vignette: 0.2 } };

const argv = process.argv.slice(2);
const opt = (name, fallback) => (argv.includes(name) ? argv[argv.indexOf(name) + 1] : fallback);
if (argv[0] === 'bench' && argv[1] !== 'http_save') {
    console.error('usage: bench-http.mjs bench http_save --lang js|rust [--iters N] [--bin path] [--size WxH]');
    process.exit(2);
}
const lang = opt('--lang', 'js');
// The JS server lives outside this repository now (a checkout of commit f94bfff)
if (argv.includes('--js-app')) jsApp.dir = path.resolve(opt('--js-app'));
const iters = Number(opt('--iters', 5));
const bin = path.resolve(opt('--bin', process.env.RUST_BIN || DEFAULT_RUST_BIN));
const [width, height] = opt('--size', '4000x3000').split('x').map(Number);

const fake = await startImmich({ library: generateLibrary({ months: 1, now: new Date(Date.now() - 60 * 24 * 3600e3) }) });
const photo = await addSyntheticPhoto(fake, { width, height, seed: 2024, takenAt: '2026-05-01T10:00:00.000Z' });
const dataDir = tempDir(`bench-${lang}-data`);
const cacheDir = tempDir(`bench-${lang}-cache`);
let server;
let peakKb = 0;
let sampler;
try {
    server = await startServer(lang, {
        rustBin: bin,
        env: { IMMICH_BASE_URL: fake.url, DATA_DIR: dataDir, CACHE_DIR: cacheDir, MODEL_DIR: process.env.PARITY_MODEL_DIR || path.join(cacheDir, 'models'), GOTIFY_TOKEN: '' },
    });
    const sample = () => {
        try {
            const kb = Number(execFileSync('ps', ['-o', 'rss=', '-p', String(server.pid)], { encoding: 'utf8' }).trim());
            if (kb > peakKb) peakKb = kb;
        } catch {
            // exited
        }
    };
    sampler = setInterval(sample, 50);
    const browser = new Browser(server);
    await browser.signIn();
    const sizes = [];
    const saveOnce = async () => {
        const t0 = performance.now();
        const job = await browser.save(photo.id, { recipe: RECIPE }, { timeout: 600000 });
        const ms = performance.now() - t0;
        if (job.status !== 'done') throw new Error(`save failed: ${job.error}`);
        const meta = await sharp(fake.uploads.get(job.result.renderedAssetId)).metadata();
        sizes.push(`${meta.width}x${meta.height}`);
        await browser.post(`/api/edit/${photo.id}/discard`, { all: true });
        return ms;
    };
    await saveOnce(); // warm-up
    const times = [];
    for (let i = 0; i < iters; i++) times.push(await saveOnce());
    sample();
    times.sort((a, b) => a - b);
    const r3 = v => Math.round(v * 1000) / 1000;
    const checksum = `${fnv1a(sizes.join(','))}-${sizes.length}`;
    console.log(JSON.stringify({
        app: 'editor-photos', lang, workload: 'http_save', iters,
        median_ms: r3(times[Math.floor(iters / 2)]), p95_ms: r3(times[Math.min(iters - 1, Math.ceil(iters * 0.95) - 1)]),
        checksum, exact: checksum, max_rss_mb: Math.round(peakKb / 1024 * 10) / 10,
    }));
} finally {
    clearInterval(sampler);
    await server?.stop().catch(() => {});
    await fake.close();
    removeDir(dataDir);
    removeDir(cacheDir);
}
