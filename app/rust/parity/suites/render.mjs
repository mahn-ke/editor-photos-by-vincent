// Render accuracy: the same recipes saved from the same synthetic original by each server; the
// uploaded JPEGs are kept in results/render-<server>/ and compared (in --server both, or whenever
// both directories exist): size, PSNR, CIEDE2000 ΔE, EXIF fields and the ICC profile.
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { HERE, addSyntheticPhoto, assert, sharp } from '../lib.mjs';

export const MIN_PSNR_DB = 40;
export const MAX_MEAN_DELTA_E = 1.0;
// Masks come from ONNX models (another runtime build may round differently) and feed the tools
export const MAX_MASK_MEAN_ABS = 0.02; // of the 0..1 range
export const MIN_TOOLS_PSNR_DB = 35;
const EXIF_FIELDS = ['Make', 'Model', 'Software', 'DateTime', 'DateTimeOriginal', 'OffsetTimeOriginal'];

export const RECIPES = {
    'straighten+adjust': { geometry: { angle: 2.5 }, adjust: { contrast: 0.3, pop: 0.2, shadows: 0.25, warmth: 0.15 } },
    'crop+rotate90': { geometry: { rotate90: 1, angle: -4, aspect: '4:3', crop: { cx: 0.45, cy: 0.55, w: 0.6, h: 0.5 } }, adjust: { brightness: 0.1 } },
    'filter-mono': { filter: { id: 'mono-contrast', strength: 0.8 }, adjust: { vignette: 0.4 } },
    'filter-learned-vivid': { filter: { id: 'learned-vivid', strength: 1 } },
    'advanced-curves': { advanced: { exposure: 0.3, clarity: 0.4, curves: { rgb: [[0.25, 0.2], [0.75, 0.82]] }, hsl: { blue: { h: 0.1, s: 0.3, l: -0.1 } }, grading: { shadows: { hue: 200, sat: 0.3 } }, sharpen: { amount: 0.5, radius: 1.2 }, vignette: { amount: -0.4 } } },
    'hdr+highlights': { adjust: { hdr: 0.6, highlights: -0.5, blackPoint: 0.2, whitePoint: 0.15, saturation: 0.3, skinTone: 0.2, blueTone: 0.3 } },
};

// The JS server's outputs: from this run (--server both / --js-app) or the goldens recorded from
// commit f94bfff (golden/), so the Rust server is still compared with the JS reference
export const GOLDEN = path.join(HERE, 'golden');
const artefact = (name, kind) => {
    const fresh = path.join(HERE, 'results', `${name}-${kind}`);
    return kind === 'js' && !existsSync(fresh) ? path.join(GOLDEN, `${name}-${kind}`) : fresh;
};
const outDir = kind => path.join(HERE, 'results', `render-${kind}`);
// mask-store.js read its 3-channel mask PNGs as interleaved samples, so the JS tools render used a
// squashed mask; the Rust port reads masks correctly. Reported, not failed (see the PR / README).
const KNOWN_JS_MASK_BUG = true;

// Minimal TIFF/EXIF reader: IFD0 and the Exif IFD, ASCII values only
export function exifFields(buffer) {
    if (!buffer) return {};
    let b = Buffer.from(buffer);
    if (b.subarray(0, 6).toString('latin1') === 'Exif\0\0') b = b.subarray(6);
    const le = b.toString('latin1', 0, 2) === 'II';
    const u16 = o => (le ? b.readUInt16LE(o) : b.readUInt16BE(o));
    const u32 = o => (le ? b.readUInt32LE(o) : b.readUInt32BE(o));
    const names = { 0x010f: 'Make', 0x0110: 'Model', 0x0131: 'Software', 0x0132: 'DateTime', 0x9003: 'DateTimeOriginal', 0x9011: 'OffsetTimeOriginal' };
    const out = {};
    const readIfd = (offset) => {
        const n = u16(offset);
        for (let i = 0; i < n; i++) {
            const e = offset + 2 + i * 12;
            const tag = u16(e), type = u16(e + 2), count = u32(e + 4);
            if (tag === 0x8769) readIfd(u32(e + 8));
            else if (names[tag] && type === 2) {
                const at = count <= 4 ? e + 8 : u32(e + 8);
                out[names[tag]] = b.toString('latin1', at, at + count).replace(/\0+$/, '');
            }
        }
    };
    readIfd(u32(4));
    return out;
}

// sRGB 8-bit → CIELAB (D65)
function lab(r, g, b) {
    const lin = v => { v /= 255; return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; };
    const R = lin(r), G = lin(g), B = lin(b);
    const X = (0.4124564 * R + 0.3575761 * G + 0.1804375 * B) / 0.95047;
    const Y = 0.2126729 * R + 0.7151522 * G + 0.0721750 * B;
    const Z = (0.0193339 * R + 0.1191920 * G + 0.9503041 * B) / 1.08883;
    const f = t => (t > 216 / 24389 ? Math.cbrt(t) : (24389 / 27 * t + 16) / 116);
    return [116 * f(Y) - 16, 500 * (f(X) - f(Y)), 200 * (f(Y) - f(Z))];
}

export function ciede2000([L1, a1, b1], [L2, a2, b2]) {
    const rad = Math.PI / 180;
    const C1 = Math.hypot(a1, b1), C2 = Math.hypot(a2, b2), Cm = (C1 + C2) / 2;
    const G = 0.5 * (1 - Math.sqrt(Cm ** 7 / (Cm ** 7 + 25 ** 7)));
    const a1p = (1 + G) * a1, a2p = (1 + G) * a2;
    const C1p = Math.hypot(a1p, b1), C2p = Math.hypot(a2p, b2);
    const h = (a, b) => { if (a === 0 && b === 0) return 0; const v = Math.atan2(b, a) / rad; return v < 0 ? v + 360 : v; };
    const h1p = h(a1p, b1), h2p = h(a2p, b2);
    const dLp = L2 - L1, dCp = C2p - C1p;
    let dhp = 0;
    if (C1p * C2p !== 0) { dhp = h2p - h1p; if (dhp > 180) dhp -= 360; else if (dhp < -180) dhp += 360; }
    const dHp = 2 * Math.sqrt(C1p * C2p) * Math.sin((dhp / 2) * rad);
    const Lpm = (L1 + L2) / 2, Cpm = (C1p + C2p) / 2;
    let hpm = h1p + h2p;
    if (C1p * C2p !== 0) hpm = Math.abs(h1p - h2p) <= 180 ? (h1p + h2p) / 2 : (h1p + h2p < 360 ? (h1p + h2p + 360) / 2 : (h1p + h2p - 360) / 2);
    const T = 1 - 0.17 * Math.cos((hpm - 30) * rad) + 0.24 * Math.cos(2 * hpm * rad) + 0.32 * Math.cos((3 * hpm + 6) * rad) - 0.2 * Math.cos((4 * hpm - 63) * rad);
    const dTheta = 30 * Math.exp(-(((hpm - 275) / 25) ** 2));
    const Rc = 2 * Math.sqrt(Cpm ** 7 / (Cpm ** 7 + 25 ** 7));
    const Sl = 1 + (0.015 * (Lpm - 50) ** 2) / Math.sqrt(20 + (Lpm - 50) ** 2);
    const Sc = 1 + 0.045 * Cpm, Sh = 1 + 0.015 * Cpm * T;
    const Rt = -Math.sin(2 * dTheta * rad) * Rc;
    return Math.sqrt((dLp / Sl) ** 2 + (dCp / Sc) ** 2 + (dHp / Sh) ** 2 + Rt * (dCp / Sc) * (dHp / Sh));
}

async function decodeRgb(bytes) {
    const { data, info } = await sharp(bytes).removeAlpha().raw().toBuffer({ resolveWithObject: true });
    return { data, width: info.width, height: info.height };
}

export async function compareImages(a, b) {
    const A = await decodeRgb(a), B = await decodeRgb(b);
    if (A.width !== B.width || A.height !== B.height) return { sameSize: false, sizeA: [A.width, A.height], sizeB: [B.width, B.height] };
    let se = 0, sumDe = 0, maxDe = 0;
    const n = A.width * A.height;
    const cache = new Map();
    const labOf = (d, j) => { const k = (d[j] << 16) | (d[j + 1] << 8) | d[j + 2]; let v = cache.get(k); if (!v) { v = lab(d[j], d[j + 1], d[j + 2]); cache.set(k, v); } return v; };
    for (let p = 0, j = 0; p < n; p++, j += 3) {
        for (let c = 0; c < 3; c++) se += (A.data[j + c] - B.data[j + c]) ** 2;
        if (A.data[j] === B.data[j] && A.data[j + 1] === B.data[j + 1] && A.data[j + 2] === B.data[j + 2]) continue;
        const de = ciede2000(labOf(A.data, j), labOf(B.data, j));
        sumDe += de;
        if (de > maxDe) maxDe = de;
    }
    const mse = se / (n * 3);
    return { sameSize: true, size: [A.width, A.height], psnr: mse === 0 ? Infinity : 10 * Math.log10(255 * 255 / mse), meanDeltaE: sumDe / n, maxDeltaE: maxDe };
}

export async function compareRenders() {
    const [ja, ra] = [artefact('render', 'js'), outDir('rust')];
    if (!existsSync(path.join(ja, 'index.json')) || !existsSync(path.join(ra, 'index.json'))) return null;
    const js = JSON.parse(readFileSync(path.join(ja, 'index.json'), 'utf8'));
    const rust = JSON.parse(readFileSync(path.join(ra, 'index.json'), 'utf8'));
    const rows = [];
    for (const name of Object.keys(RECIPES)) {
        if (!js[name] || !rust[name]) { rows.push({ recipe: name, ok: false, error: 'missing render' }); continue; }
        const metrics = await compareImages(readFileSync(path.join(ja, `${name}.jpg`)), readFileSync(path.join(ra, `${name}.jpg`)));
        const exifSame = EXIF_FIELDS.every(f => js[name].exif[f] === rust[name].exif[f]);
        const ok = metrics.sameSize && metrics.psnr >= MIN_PSNR_DB && metrics.meanDeltaE <= MAX_MEAN_DELTA_E && exifSame
            && js[name].icc === rust[name].icc && js[name].chroma === rust[name].chroma;
        rows.push({ recipe: name, ok, ...metrics, exifSame, exif: { js: js[name].exif, rust: rust[name].exif }, icc: { js: js[name].icc, rust: rust[name].icc }, chromaSubsampling: { js: js[name].chroma, rust: rust[name].chroma }, bytes: { js: js[name].bytes, rust: rust[name].bytes } });
    }
    // Masks and the tools render (suites/masks.mjs)
    const masks = [];
    const [jm, rm] = [artefact('masks', 'js'), path.join(HERE, 'results', 'masks-rust')];
    if (existsSync(path.join(jm, 'info.json')) && existsSync(path.join(rm, 'info.json'))) {
        const ji = JSON.parse(readFileSync(path.join(jm, 'info.json'), 'utf8'));
        const ri = JSON.parse(readFileSync(path.join(rm, 'info.json'), 'utf8'));
        for (const kind of ['sky', 'subject', 'depth']) {
            if (!existsSync(path.join(jm, `${kind}.png`)) || !existsSync(path.join(rm, `${kind}.png`))) { masks.push({ kind, ok: false, error: 'missing' }); continue; }
            const a = await sharp(path.join(jm, `${kind}.png`)).extractChannel(0).raw().toBuffer({ resolveWithObject: true });
            const b = await sharp(path.join(rm, `${kind}.png`)).extractChannel(0).raw().toBuffer({ resolveWithObject: true });
            if (a.info.width !== b.info.width || a.info.height !== b.info.height) { masks.push({ kind, ok: false, error: 'size differs' }); continue; }
            let sum = 0, max = 0;
            for (let i = 0; i < a.data.length; i++) { const d = Math.abs(a.data[i] - b.data[i]) / 255; sum += d; if (d > max) max = d; }
            const meanAbs = sum / a.data.length;
            masks.push({ kind, ok: meanAbs <= MAX_MASK_MEAN_ABS, meanAbs, maxAbs: max, coverage: { js: ji.coverage[kind], rust: ri.coverage[kind] } });
        }
        masks.push({ kind: 'info', ok: ji.width === ri.width && ji.height === ri.height && JSON.stringify(ji.kinds) === JSON.stringify(ri.kinds) && ji.faces.length === ri.faces.length, js: ji, rust: ri });
        if (existsSync(path.join(jm, 'tools.jpg')) && existsSync(path.join(rm, 'tools.jpg'))) {
            const m = await compareImages(readFileSync(path.join(jm, 'tools.jpg')), readFileSync(path.join(rm, 'tools.jpg')));
            const close = m.sameSize && m.psnr >= MIN_TOOLS_PSNR_DB;
            masks.push({ kind: 'tools render', ok: close || (KNOWN_JS_MASK_BUG && m.sameSize), expectedDifference: !close && KNOWN_JS_MASK_BUG ? 'JS 3-channel mask bug, fixed in Rust' : undefined, ...m });
        }
        console.log(`\nmasks (JS vs Rust, mean |Δ| ≤ ${MAX_MASK_MEAN_ABS}; tools render PSNR ≥ ${MIN_TOOLS_PSNR_DB} dB)`);
        for (const m of masks) console.log(`${m.kind.padEnd(13)} ${m.meanAbs !== undefined ? `mean |Δ| ${m.meanAbs.toFixed(4)} max ${m.maxAbs.toFixed(3)} coverage ${m.coverage.js?.toFixed(3)}/${m.coverage.rust?.toFixed(3)}` : m.psnr !== undefined ? `PSNR ${m.psnr.toFixed(2)} dB, mean ΔE ${m.meanDeltaE.toFixed(3)}` : (m.error ?? '')} ${m.expectedDifference ? `EXPECTED (${m.expectedDifference})` : m.ok ? 'OK' : 'FAIL'}`);
    }
    // Suggestion outcomes (informational: the grader decides, small numeric differences may flip a borderline photo)
    const [js_, rs_] = [existsSync(path.join(HERE, 'results', 'suggest-js.json')) ? path.join(HERE, 'results', 'suggest-js.json') : path.join(GOLDEN, 'suggest-js.json'), path.join(HERE, 'results', 'suggest-rust.json')];
    let suggest = null;
    if (existsSync(js_) && existsSync(rs_)) {
        const a = JSON.parse(readFileSync(js_, 'utf8')), b = JSON.parse(readFileSync(rs_, 'utf8'));
        suggest = { js: a, rust: b, sameOutcomes: a.outcomes.filter((o, i) => o === b.outcomes[i]).length, of: a.outcomes.length };
        console.log(`\nsuggestion outcomes on the same synthetic photos: ${suggest.sameOutcomes}/${suggest.of} identical (js ${a.outcomes.join(',')} | rust ${b.outcomes.join(',')})`);
    }
    const result = { thresholds: { MIN_PSNR_DB, MAX_MEAN_DELTA_E, MAX_MASK_MEAN_ABS, MIN_TOOLS_PSNR_DB }, ok: rows.every(r => r.ok) && masks.every(m => m.ok), rows, masks, suggest };
    writeFileSync(path.join(HERE, 'results', 'render-accuracy.json'), JSON.stringify(result, null, 2));
    console.log(`\nrender accuracy (JS vs Rust, thresholds PSNR ≥ ${MIN_PSNR_DB} dB, mean ΔE00 ≤ ${MAX_MEAN_DELTA_E})`);
    console.log(`${'recipe'.padEnd(22)} ${'size'.padEnd(11)} ${'PSNR dB'.padStart(8)} ${'meanΔE'.padStart(7)} ${'maxΔE'.padStart(7)}  EXIF ICC  ok`);
    for (const r of rows) {
        console.log(`${r.recipe.padEnd(22)} ${(r.sameSize ? r.size.join('×') : 'DIFFERENT').padEnd(11)} ${(r.psnr ?? NaN).toFixed(2).padStart(8)} ${(r.meanDeltaE ?? NaN).toFixed(3).padStart(7)} ${(r.maxDeltaE ?? NaN).toFixed(2).padStart(7)}  ${r.exifSame ? 'same' : 'DIFF'} ${r.icc?.js === r.icc?.rust ? 'same' : 'DIFF'} ${r.ok ? 'OK' : 'FAIL'}`);
    }
    return result;
}

export default {
    name: 'render',
    scenarios: [
        {
            name: 'saves every reference recipe from a synthetic 1600×1200 JPEG (kept for the JS/Rust comparison)', maps: 'render accuracy (new)',
            async run({ kind, signedIn, fake }) {
                const b = await signedIn();
                const photo = await addSyntheticPhoto(fake, { width: 1600, height: 1200, seed: 42, takenAt: '2026-06-01T08:30:00.000Z' });
                const dir = outDir(kind);
                rmSync(dir, { recursive: true, force: true });
                mkdirSync(dir, { recursive: true });
                const index = {};
                for (const [name, recipe] of Object.entries(RECIPES)) {
                    const job = await b.save(photo.id, { recipe });
                    assert.equal(job.status, 'done', `${name}: ${job.error}`);
                    const bytes = fake.uploads.get(job.result.renderedAssetId);
                    const meta = await sharp(bytes).metadata();
                    assert.equal(meta.format, 'jpeg');
                    assert.equal(job.result.width, meta.width);
                    assert.equal(job.result.height, meta.height);
                    writeFileSync(path.join(dir, `${name}.jpg`), bytes);
                    index[name] = { width: meta.width, height: meta.height, bytes: bytes.length, exif: exifFields(meta.exif), icc: Boolean(meta.icc), chroma: meta.chromaSubsampling };
                    // Discard again so every recipe renders from the untouched original
                    assert.equal((await b.post(`/api/edit/${photo.id}/discard`, { all: true })).status, 200);
                }
                writeFileSync(path.join(dir, 'index.json'), JSON.stringify(index, null, 2));
                const first = index['straighten+adjust'];
                assert.equal(first.exif.Make, 'Fake');
                assert.equal(first.exif.Model, 'Camera');
                assert.equal(first.exif.Software, 'editor.photos.by.vincent.mahn.ke');
                assert.equal(first.exif.DateTimeOriginal, '2026:06:01 09:30:00', 'wall time from localDateTime (+1 h in the fake)');
                assert.equal(first.exif.OffsetTimeOriginal, '+01:00');
                assert.equal(first.exif.DateTime, first.exif.DateTimeOriginal);
                assert.ok(first.icc, 'sRGB ICC profile embedded');
                assert.equal(first.chroma, '4:4:4');
                const crop = index['crop+rotate90'];
                assert.ok(crop.width < 1200 && crop.height < 1600, `cropped from the rotated 1200×1600 photo: ${crop.width}×${crop.height}`);
            },
        },
    ],
};
