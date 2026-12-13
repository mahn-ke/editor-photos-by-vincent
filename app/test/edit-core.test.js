import assert from 'node:assert/strict';
import { test } from 'node:test';
import { constrainRect, defaultRect, fitsInside, maxRectAt, outputMapping, outputSize } from '../public/edit/geometry.js';
import { applyTone, createImage, luminance, render, toRGB8, toRGBA8 } from '../public/edit/pipeline.js';
import { defaultRecipe, describeRecipe, isIdentity, normalizeRecipe } from '../public/edit/recipe.js';

function chart(width = 64, height = 48) {
    // Horizontal grey ramp in the top half, coloured patches in the bottom half
    const img = createImage(width, height);
    const patches = [[0.8, 0.55, 0.45], [0.25, 0.45, 0.8], [0.3, 0.6, 0.3], [0.9, 0.85, 0.2]];
    for (let y = 0; y < height; y++) {
        for (let x = 0; x < width; x++) {
            const j = (y * width + x) * 3;
            if (y < height / 2) {
                const v = x / (width - 1);
                img.data[j] = v; img.data[j + 1] = v; img.data[j + 2] = v;
            } else {
                const p = patches[Math.floor((x / width) * patches.length)];
                img.data.set(p, j);
            }
        }
    }
    return img;
}

const mean = arr => arr.reduce((a, b) => a + b, 0) / arr.length;
const meanLuma = img => mean(Array.from(luminance(img)));
const saturationOf = img => {
    let s = 0;
    for (let j = 0; j < img.data.length; j += 3) s += Math.max(img.data[j], img.data[j + 1], img.data[j + 2]) - Math.min(img.data[j], img.data[j + 1], img.data[j + 2]);
    return s / (img.data.length / 3);
};
const withAdjust = values => normalizeRecipe({ adjust: values });
const tone = (img, values) => applyTone({ ...img, data: Float32Array.from(img.data) }, withAdjust(values));

test('recipes are clamped and unknown values dropped', () => {
    const r = normalizeRecipe({ adjust: { contrast: 5, pop: -1, nonsense: 3 }, geometry: { angle: 90, rotate90: -1, aspect: 'weird' }, filter: { id: 'x'.repeat(99) } });
    assert.equal(r.adjust.contrast, 1);
    assert.equal(r.adjust.pop, 0);
    assert.equal(r.adjust.nonsense, undefined);
    assert.equal(r.geometry.angle, 45);
    assert.equal(r.geometry.rotate90, 3);
    assert.equal(r.geometry.aspect, 'free');
    assert.equal(r.filter.id, 'none');
    assert.ok(isIdentity(defaultRecipe()));
    assert.ok(!isIdentity({ geometry: { angle: 0.1 } }));
    assert.equal(describeRecipe({ geometry: { angle: -4.7 }, adjust: { pop: 0.2 } }), 'Straighten −4.7°, Pop +0.20');
});

test('the empty recipe leaves pixels unchanged', () => {
    const img = chart();
    const out = render(img, defaultRecipe());
    assert.equal(out.width, img.width);
    assert.equal(out.height, img.height);
    let maxDiff = 0;
    for (let j = 0; j < img.data.length; j++) maxDiff = Math.max(maxDiff, Math.abs(out.data[j] - img.data[j]));
    assert.ok(maxDiff < 1e-5, `max diff ${maxDiff}`);
});

test('sliders move the image in the expected direction', () => {
    const img = chart();
    const base = meanLuma(img);
    assert.ok(meanLuma(tone(img, { brightness: 0.6 })) > base + 0.03);
    assert.ok(meanLuma(tone(img, { brightness: -0.6 })) < base - 0.03);
    assert.ok(meanLuma(tone(img, { shadows: 0.8 })) > base);
    assert.ok(meanLuma(tone(img, { whitePoint: 0.8 })) > base);
    assert.ok(meanLuma(tone(img, { blackPoint: 0.8 })) < base);
    assert.ok(saturationOf(tone(img, { saturation: 0.7 })) > saturationOf(img));
    assert.ok(saturationOf(tone(img, { saturation: -1 })) < 0.01, 'saturation -1 is greyscale');
    const warm = tone(img, { warmth: 1 });
    const j = (40 * 64 + 2) * 3; // a patch pixel
    assert.ok(warm.data[j] > img.data[j] && warm.data[j + 2] < img.data[j + 2], 'warmth shifts red up, blue down');
    const vignetted = tone(img, { vignette: 1 });
    assert.ok(vignetted.data[0] < img.data[0] + 1e-6 && Math.abs(vignetted.data[(24 * 64 + 32) * 3] - img.data[(24 * 64 + 32) * 3]) < 0.02);
});

test('contrast spreads the grey ramp without clipping it', () => {
    const img = chart();
    const out = tone(img, { contrast: 1 });
    const dark = out.data[(5 * 64 + 10) * 3];
    const light = out.data[(5 * 64 + 54) * 3];
    assert.ok(dark < img.data[(5 * 64 + 10) * 3]);
    assert.ok(light > img.data[(5 * 64 + 54) * 3]);
    assert.ok(out.data[(5 * 64 + 63) * 3] <= 1 && out.data[(5 * 64) * 3] >= 0);
});

test('the largest rotated crop stays inside the image', () => {
    for (const angle of [0, 3.5, -12, 30, 45]) {
        for (const aspect of [4 / 3, 1, 9 / 16]) {
            const rect = { cx: 2000, cy: 1500, ...maxRectAt(4000, 3000, angle, aspect) };
            assert.ok(fitsInside(rect, 4000, 3000, angle), `${angle}° ${aspect}`);
            const bigger = { ...rect, w: rect.w * 1.01, h: rect.h * 1.01 };
            assert.ok(!fitsInside(bigger, 4000, 3000, angle), 'and is maximal');
        }
    }
    // At 0° with the image's own aspect the default crop is the whole image
    const full = defaultRect(4000, 3000, 0);
    assert.equal(Math.round(full.w), 4000);
    assert.equal(Math.round(full.h), 3000);
});

test('constraining moves a crop inwards before shrinking it', () => {
    const moved = constrainRect({ cx: 3900, cy: 1500, w: 1000, h: 750 }, 4000, 3000, 0);
    assert.equal(moved.w, 1000);
    assert.equal(moved.cx, 3500);
    const shrunk = constrainRect({ cx: 2000, cy: 1500, w: 4000, h: 3000 }, 4000, 3000, 5);
    assert.ok(shrunk.w < 4000 && Math.abs(shrunk.w / shrunk.h - 4 / 3) < 1e-9);
    assert.ok(fitsInside(shrunk, 4000, 3000, 5));
});

test('output mapping undoes 90° rotations', () => {
    const p = [0, 0];
    // Rotated 90° clockwise: the output's top-left comes from the source's bottom-left
    const map = outputMapping({ rotate90: 1, angle: 0, crop: null }, 400, 300, 300, 400);
    map(0, 0, p);
    assert.ok(Math.abs(p[0] - 0.5) < 1e-9 && Math.abs(p[1] - 299.5) < 1e-9, JSON.stringify(p));
    assert.deepEqual(outputSize({ rotate90: 1, angle: 0, crop: null }, 400, 300), { width: 300, height: 400 });
    assert.deepEqual(outputSize({ rotate90: 0, angle: 0, crop: { cx: 0.5, cy: 0.5, w: 0.5, h: 0.5 } }, 400, 300), { width: 200, height: 150 });
});

test('straightening a tilted line makes it level', () => {
    // A dark line rising 4° to the right; rotating by -4° must flatten it
    const W = 200, H = 120;
    const img = createImage(W, H);
    img.data.fill(1);
    const tan = Math.tan((4 * Math.PI) / 180);
    for (let x = 0; x < W; x++) {
        const y = Math.round(H / 2 - (x - W / 2) * tan);
        for (let t = -1; t <= 1; t++) img.data.fill(0, ((y + t) * W + x) * 3, ((y + t) * W + x) * 3 + 3);
    }
    const out = render(img, { geometry: { angle: 4 } });
    const rowOfLine = x => {
        let best = 0, bestV = 2;
        for (let y = 0; y < out.height; y++) {
            const v = out.data[(y * out.width + x) * 3];
            if (v < bestV) { bestV = v; best = y; }
        }
        return best;
    };
    assert.ok(Math.abs(rowOfLine(10) - rowOfLine(out.width - 10)) <= 1, `${rowOfLine(10)} vs ${rowOfLine(out.width - 10)}`);
});

test('lifting shadows keeps near-black noise grey and lifts pure black too', () => {
    // A dark area like a JPEG-compressed shadow: near-black blocks with a little chroma
    // noise (and some pixels at exactly 0), next to bright snow
    const width = 64, height = 32;
    const img = createImage(width, height);
    for (let y = 0; y < height; y++) {
        for (let x = 0; x < width; x++) {
            const j = (y * width + x) * 3;
            if (x >= 48) { img.data.set([0.85, 0.86, 0.88], j); continue; }
            const block = ((x >> 3) + (y >> 3)) % 3;
            img.data.set(block === 0 ? [0, 0, 0] : block === 1 ? [0.012, 0, 0.008] : [0, 0.004, 0.012], j);
        }
    }
    const out = applyTone({ width, height, data: Float32Array.from(img.data) }, normalizeRecipe({ adjust: { shadows: 0.5 } }));
    for (let y = 0; y < height; y++) {
        for (let x = 0; x < 40; x++) {
            const j = (y * width + x) * 3;
            const [r, g, b] = out.data.subarray(j, j + 3);
            assert.ok(Math.max(r, g, b) - Math.min(r, g, b) < 0.06, `no colour blotch at ${x},${y}: ${[r, g, b]}`);
            assert.ok(r + g + b > 0.15, `lifted at ${x},${y}: ${[r, g, b]}`);
        }
    }
});

test('no slider combination produces invalid pixels', () => {
    const img = chart();
    img.data.fill(0, 0, 3);
    img.data.fill(1, 3, 6);
    const values = { hdr: 1, brightness: 1, contrast: 1, whitePoint: 1, highlights: -1, shadows: 1, blackPoint: 1, saturation: 1, warmth: 1, tint: -1, skinTone: 1, blueTone: 1, pop: 1, vignette: 1 };
    const keys = Object.keys(values);
    for (let i = 0; i < keys.length; i++) {
        for (let j = i; j < keys.length; j++) {
            for (const sign of [1, -1]) {
                const adjust = { [keys[i]]: values[keys[i]] * sign, [keys[j]]: values[keys[j]] };
                const out = tone(img, adjust);
                assert.ok(!out.data.some(Number.isNaN), JSON.stringify(adjust));
            }
        }
    }
});

test('advanced adjustments: identity, exposure, curves, HSL and grading', async () => {
    const { curveLut, normalizeAdvanced } = await import('../public/edit/advanced.js');
    const img = chart();
    const same = render(img, { advanced: normalizeAdvanced({}) });
    assert.ok(same.data.every((v, i) => Math.abs(v - img.data[i]) < 1e-5), 'defaults change nothing');
    const lut = curveLut([[0.25, 0.15], [0.75, 0.85]]);
    assert.ok(lut[256] < 0.2 && lut[768] > 0.8 && lut[0] === 0 && lut[1024] === 1, 'S-curve passes through its points');
    for (let k = 1; k <= 1024; k++) assert.ok(lut[k] >= lut[k - 1] - 1e-6, 'monotone');
    const brighter = render(img, { advanced: { exposure: 1 } });
    assert.ok(meanLuma(brighter) > meanLuma(img) + 0.05);
    const j = (40 * 64 + 20) * 3; // blue patch
    const blueSat = render(img, { advanced: { hsl: { blue: { s: -1 } } } });
    const chroma = (d, k) => Math.max(d[k], d[k + 1], d[k + 2]) - Math.min(d[k], d[k + 1], d[k + 2]);
    assert.ok(chroma(blueSat.data, j) < chroma(img.data, j) * 0.5, 'blue band desaturated');
    const graded = render(img, { advanced: { grading: { shadows: { hue: 180, sat: 1 } } } });
    const dark = (5 * 64 + 4) * 3;
    assert.ok(graded.data[dark + 2] > img.data[dark + 2] && graded.data[dark] < img.data[dark] + 1e-6, 'teal shadows');
    for (const adv of [{ dehaze: 1 }, { dehaze: -1 }, { clarity: 1 }, { sharpen: { amount: 1 } }, { noise: 1 }, { grain: 1 }, { vignette: { amount: -1 } }, { levels: { inBlack: 0.5, inWhite: 0.5 } }]) {
        assert.ok(!render(img, { advanced: adv }).data.some(Number.isNaN), JSON.stringify(adv));
    }
});

test('the preview shows exactly the pixels that get saved', () => {
    const img = createImage(37, 11);
    for (let i = 0; i < img.data.length; i++) img.data[i] = ((i * 7919) % 1000) / 999;
    const saved = toRGB8(img);
    const shown = toRGBA8(img);
    for (let p = 0; p < 37 * 11; p++) {
        for (let c = 0; c < 3; c++) assert.equal(shown[p * 4 + c], saved[p * 3 + c], `pixel ${p} channel ${c}`);
    }
});
